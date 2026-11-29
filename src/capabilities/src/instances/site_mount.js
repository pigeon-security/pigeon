// The matched first path segment owns the request, including misses in its release.
let mountTable;

export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    mountTable ??= JSON.parse(env.PIGEON_MOUNTS);
    const segment = url.pathname.split("/", 3)[1];
    const mount = mountTable.find(m => m.hostname === url.hostname && m.segment === segment);
    if (!mount) {
      if (mountTable.some(m => m.hostname === url.hostname)) {
        const redirects = JSON.parse(env.PIGEON_REDIRECTS || "{}");
        if (!Object.hasOwn(redirects, url.hostname)) return plain(404, "Not found.");
      }
      return mountFallback.fetch(request, env, ctx);
    }

    const base = `/${mount.segment}`;
    if (url.pathname === base) {
      url.pathname = `${base}/`;
      return new Response(null, {
        status: 308, headers: { location: url.toString(), "cache-control": "no-store" },
      });
    }

    if (mount.auth) {
      // No protected content may serve until the trusted authorizer is installed.
      if (typeof authorizeMount !== "function") return plain(503, "Site sign-in unavailable.");
      const stop = await authorizeMount(request, env, mount);
      if (stop) return stop;
    }
    if (request.method !== "GET" && request.method !== "HEAD") {
      return plain(405, "Method not allowed.", { allow: "GET, HEAD" });
    }
    let relative;
    try {
      relative = decodeURIComponent(url.pathname.slice(base.length));
    } catch {
      return plain(400, "Bad path.");
    }
    if (relative === "/_pigeon" || relative.startsWith("/_pigeon/")) {
      return plain(404, "Not found.");
    }
    const bucket = env[mount.binding];
    if (!bucket) return plain(503, "The site's release bucket is unavailable.");
    const answer = await serveSite(request, bucket, relative);
    const response = new Response(answer.body, answer);
    // Public script can run only with an opaque origin. Private pages need their
    // same-origin cookies to load CSS/images, so scripts stay disabled there.
    response.headers.set("content-security-policy", mount.auth
      ? "sandbox allow-same-origin"
      : "sandbox allow-scripts");
    response.headers.set("x-content-type-options", "nosniff");
    if (mount.auth) {
      response.headers.set("cache-control", "private, no-store");
      response.headers.set("cross-origin-resource-policy", "same-origin");
    }
    return response;
  },
};
