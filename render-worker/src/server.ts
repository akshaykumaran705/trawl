// HTTP front for the render pool.
//
//   POST /render   {url, html?, timeoutMs?} -> RenderResult
//   GET  /stats    pool counters
//   GET  /healthz
//
// When the queue is full the server answers 503 so the Rust crawler keeps the
// page un-rendered instead of piling up work.

import http from "node:http";
import { RenderPool, Saturated, type RenderRequest } from "./renderer.js";

const PORT = Number(process.env.PORT ?? 3100);
const pool = new RenderPool({
  concurrency: Number(process.env.RENDER_CONCURRENCY ?? 4),
  pagesPerContext: Number(process.env.PAGES_PER_CONTEXT ?? 50),
  maxQueue: Number(process.env.MAX_QUEUE ?? 64),
  executablePath: process.env.CHROME_PATH || undefined,
  hostResolverRules: process.env.HOST_RESOLVER_RULES || undefined,
});

function readBody(req: http.IncomingMessage, limit = 8 * 1024 * 1024): Promise<string> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    let size = 0;
    req.on("data", (c: Buffer) => {
      size += c.length;
      if (size > limit) {
        reject(new Error("body too large"));
        req.destroy();
      } else chunks.push(c);
    });
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    req.on("error", reject);
  });
}

function send(res: http.ServerResponse, code: number, body: unknown) {
  const s = JSON.stringify(body);
  res.writeHead(code, { "content-type": "application/json", "content-length": Buffer.byteLength(s) });
  res.end(s);
}

const server = http.createServer(async (req, res) => {
  try {
    if (req.method === "GET" && req.url === "/healthz") return send(res, 200, { ok: true });
    if (req.method === "GET" && req.url === "/stats") {
      const s = pool.stats;
      return send(res, 200, { ...s, queued: pool.queued, meanMs: s.rendered ? Math.round(s.totalMs / s.rendered) : 0 });
    }
    if (req.method === "POST" && req.url === "/render") {
      const body = JSON.parse(await readBody(req)) as RenderRequest;
      if (!body.url) return send(res, 400, { ok: false, error: "url required" });
      const out = await pool.render(body);
      return send(res, 200, out);
    }
    send(res, 404, { ok: false, error: "not found" });
  } catch (e) {
    if (e instanceof Saturated) return send(res, 503, { ok: false, error: e.message });
    send(res, 500, { ok: false, error: e instanceof Error ? e.message : String(e) });
  }
});

pool.start().then(() => {
  server.listen(PORT, "127.0.0.1", () => console.error(`render-worker listening on :${PORT}`));
});

for (const sig of ["SIGINT", "SIGTERM"] as const) {
  process.on(sig, async () => {
    server.close();
    await pool.stop();
    process.exit(0);
  });
}
