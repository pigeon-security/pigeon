// Broker protected path mounts before reading any object, including an error document.
const encoder = new TextEncoder();
const MAX_CEREMONY_BYTES = 24 * 1024;

function closed() {
  return new Response("Site access is unavailable.", {
    status: 503,
    headers: { "Cache-Control": "private, no-store" },
  });
}

async function ceremonyBody(request) {
  if (!request.body) return null;
  const reader = request.body.getReader();
  const bytes = new Uint8Array(MAX_CEREMONY_BYTES);
  let length = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (length + value.length > bytes.length) return null;
      bytes.set(value, length);
      length += value.length;
    }
    return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(0, length)));
  } catch {
    return null;
  } finally {
    await reader.cancel().catch(() => {});
  }
}

export async function authorizeMount(request, env, mounted) {
  try {
    const key = env[mounted.auth];
    const rpc = new URL(env.SITE_MOUNT_AUTH_ORIGIN);
    if (typeof key !== "string" || !/^[a-f0-9]{64}$/.test(key) ||
        rpc.protocol !== "https:" || rpc.origin !== env.SITE_MOUNT_AUTH_ORIGIN) return closed();
    const url = new URL(request.url);
    const body = JSON.stringify({
      host: url.hostname,
      segment: mounted.segment,
      method: request.method,
      path: url.pathname,
      search: url.search,
      cookie: request.headers.get("Cookie") ?? "",
      origin: request.headers.get("Origin") ?? "",
      fetch_site: request.headers.get("Sec-Fetch-Site") ?? "",
      body: request.method === "POST" && url.pathname.startsWith(`/${mounted.segment}/_pigeon/`)
        ? await ceremonyBody(request) : null,
    });
    const time = Date.now().toString();
    const signer = await crypto.subtle.importKey("raw", encoder.encode(key), {
      name: "HMAC", hash: "SHA-256",
    }, false, ["sign"]);
    const signature = Array.from(new Uint8Array(await crypto.subtle.sign(
      "HMAC", signer, encoder.encode(`${time}\n${body}`),
    )), byte => byte.toString(16).padStart(2, "0")).join("");
    const answer = await fetch(new URL("/internal/site-mount-auth", rpc), {
      method: "POST",
      redirect: "error",
      headers: {
        "Content-Type": "application/json",
        "X-Pigeon-Mount-Auth": `t=${time},v1=${signature}`,
      },
      body,
    });
    if (answer.status === 204) return null;
    if (![200, 400, 401, 403, 404, 405, 429].includes(answer.status)) return closed();
    const headers = new Headers();
    for (const name of ["Content-Type", "Content-Security-Policy", "Set-Cookie", "X-Content-Type-Options", "Referrer-Policy"]) {
      const value = answer.headers.get(name);
      if (value !== null) headers.set(name, value);
    }
    headers.set("Cache-Control", "private, no-store");
    headers.set("Cross-Origin-Resource-Policy", "same-origin");
    return new Response(request.method === "HEAD" ? null : answer.body, { status: answer.status, headers });
  } catch {
    return closed();
  }
}
