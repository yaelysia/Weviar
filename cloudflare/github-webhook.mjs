const MAX_PAYLOAD_BYTES = 25 * 1024 * 1024;

export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    if (url.pathname !== env.WEBHOOK_PATH || url.search) {
      return new Response(null, { status: 404 });
    }
    if (request.method !== "POST") {
      return new Response(null, { status: 405, headers: { Allow: "POST" } });
    }

    const contentType = request.headers.get("Content-Type")?.split(";")[0].trim().toLowerCase();
    if (contentType !== "application/json") {
      return new Response(null, { status: 415 });
    }
    const signature = request.headers.get("X-Hub-Signature-256") ?? "";
    const delivery = request.headers.get("X-GitHub-Delivery") ?? "";
    const event = request.headers.get("X-GitHub-Event") ?? "";
    if (!/^sha256=[a-f0-9]{64}$/.test(signature) ||
        !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i.test(delivery) ||
        !/^[a-z][a-z0-9_]*$/.test(event)) {
      return new Response(null, { status: 400 });
    }

    const size = Number(request.headers.get("Content-Length"));
    if (!Number.isSafeInteger(size) || size < 1 || size > MAX_PAYLOAD_BYTES || !request.body) {
      return new Response(null, { status: 413 });
    }

    // Keep the signed bytes intact and let the runtime set Content-Length.
    const { readable, writable } = new FixedLengthStream(size);
    const upload = request.body.pipeTo(writable);
    ctx.waitUntil(upload.catch(() => {}));
    try {
      const upstream = await env.WEBHOOK_RECEIVER.fetch(new Request(new URL(env.WEBHOOK_PATH, env.ORIGIN), {
        method: "POST",
        redirect: "manual",
        headers: {
          "Content-Type": "application/json",
          "X-Hub-Signature-256": signature,
          "X-GitHub-Delivery": delivery,
          "X-GitHub-Event": event,
        },
        body: readable,
      }));
      if (upstream.status >= 300 && upstream.status < 400) {
        return new Response(null, { status: 502 });
      }
      return upstream;
    } catch {
      return new Response(null, { status: 503 });
    }
  },
};
