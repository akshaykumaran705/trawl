// Render pool: a single Chromium, a fixed number of isolated browser
// contexts, and per-page control through a raw CDP session.
//
// Design choices that matter for a crawler:
// - Render from the bytes the crawler already fetched. The main document is
//   fulfilled from the request body, so rendering never re-fetches the page
//   and never bypasses the crawler's politeness controller.
// - Block what the DOM does not need (images, fonts, media, trackers) at the
//   network layer with CDP `Network.setBlockedURLs`.
// - "Done" means quiet: no requests in flight and the DOM text stopped
//   growing, bounded by a hard deadline. `networkidle` alone waits too long
//   on chatty pages and too little on pages that render after a timer.
// - Contexts are recycled after N pages to bound memory from leaky sites.

import { chromium, type Browser, type BrowserContext, type CDPSession, type Page } from "playwright-core";

export interface RenderRequest {
  url: string;
  html?: string;
  timeoutMs?: number;
}

export interface RenderResult {
  ok: boolean;
  html?: string;
  textLength?: number;
  durationMs: number;
  requests: number;
  blocked: number;
  jsHeapUsedMB?: number;
  error?: string;
}

export const BLOCKED_URL_PATTERNS = [
  "*.png", "*.jpg", "*.jpeg", "*.gif", "*.webp", "*.avif", "*.ico", "*.svg",
  "*.woff", "*.woff2", "*.ttf", "*.otf", "*.eot",
  "*.mp4", "*.webm", "*.mp3", "*.m4a", "*.ogg",
  "*google-analytics.com*", "*googletagmanager.com*", "*doubleclick.net*",
  "*facebook.net*", "*hotjar.com*", "*segment.io*",
];

const BLOCKED_RESOURCE_TYPES = new Set(["image", "media", "font", "stylesheet"]);

interface Slot {
  context: BrowserContext;
  uses: number;
}

export interface PoolOptions {
  concurrency: number;
  pagesPerContext: number;
  maxQueue: number;
  executablePath?: string;
  hostResolverRules?: string;
}

export class Saturated extends Error {}

export class RenderPool {
  private browser!: Browser;
  private free: Slot[] = [];
  private waiters: Array<(s: Slot) => void> = [];
  public stats = { rendered: 0, failed: 0, rejected: 0, totalMs: 0, recycled: 0 };

  constructor(private opts: PoolOptions) {}

  async start(): Promise<void> {
    const args = ["--disable-gpu", "--disable-dev-shm-usage", "--no-proxy-server", "--mute-audio"];
    if (process.getuid?.() === 0) args.push("--no-sandbox");
    if (this.opts.hostResolverRules) args.push(`--host-resolver-rules=${this.opts.hostResolverRules}`);
    this.browser = await chromium.launch({ headless: true, executablePath: this.opts.executablePath, args });
    for (let i = 0; i < this.opts.concurrency; i++) this.free.push(await this.newSlot());
  }

  async stop(): Promise<void> {
    await this.browser?.close();
  }

  get queued(): number {
    return this.waiters.length;
  }

  private async newSlot(): Promise<Slot> {
    const context = await this.browser.newContext({
      javaScriptEnabled: true,
      serviceWorkers: "block",
      acceptDownloads: false,
      viewport: { width: 1280, height: 800 },
      userAgent: "TrawlBot/0.1 (+https://github.com/akshaykumaran705/trawl) HeadlessChrome",
    });
    return { context, uses: 0 };
  }

  private acquire(): Promise<Slot> {
    const s = this.free.pop();
    if (s) return Promise.resolve(s);
    if (this.waiters.length >= this.opts.maxQueue) {
      this.stats.rejected++;
      return Promise.reject(new Saturated("render pool saturated"));
    }
    return new Promise((resolve) => this.waiters.push(resolve));
  }

  private async release(slot: Slot): Promise<void> {
    if (slot.uses >= this.opts.pagesPerContext) {
      this.stats.recycled++;
      await slot.context.close().catch(() => undefined);
      slot = await this.newSlot();
    }
    const w = this.waiters.shift();
    if (w) w(slot);
    else this.free.push(slot);
  }

  async render(req: RenderRequest): Promise<RenderResult> {
    const slot = await this.acquire();
    slot.uses++;
    const started = Date.now();
    let page: Page | undefined;
    const counters = { requests: 0, blocked: 0, inflight: 0 };
    try {
      page = await slot.context.newPage();
      const cdp = await slot.context.newCDPSession(page);
      await wireNetwork(cdp, counters);
      await cdp.send("Performance.enable");

      // Serve the main document from the crawler's bytes; drop heavy assets.
      await page.route("**/*", async (route) => {
        const r = route.request();
        if (r.isNavigationRequest() && r.frame() === page!.mainFrame() && req.html !== undefined) {
          return route.fulfill({ status: 200, contentType: "text/html; charset=utf-8", body: req.html });
        }
        if (BLOCKED_RESOURCE_TYPES.has(r.resourceType())) {
          counters.blocked++;
          return route.abort("blockedbyclient");
        }
        return route.continue();
      });

      const deadline = started + (req.timeoutMs ?? 8000);
      await page.goto(req.url, { waitUntil: "domcontentloaded", timeout: Math.max(1000, deadline - Date.now()) });
      await waitForQuiet(page, counters, deadline);

      // Snapshot through CDP rather than page.content(): it serialises the
      // live DOM in one round trip, including shadow-free framework output.
      const { root } = await cdp.send("DOM.getDocument", { depth: -1 });
      const { outerHTML } = await cdp.send("DOM.getOuterHTML", { nodeId: root.nodeId });
      const text = await cdp.send("Runtime.evaluate", {
        expression: "document.body ? document.body.innerText.length : 0",
        returnByValue: true,
      });
      const perf = await cdp.send("Performance.getMetrics");
      const heap = perf.metrics.find((m) => m.name === "JSHeapUsedSize")?.value ?? 0;
      await cdp.detach().catch(() => undefined);

      const durationMs = Date.now() - started;
      this.stats.rendered++;
      this.stats.totalMs += durationMs;
      return {
        ok: true,
        html: "<!doctype html>" + outerHTML,
        textLength: Number(text.result.value ?? 0),
        durationMs,
        requests: counters.requests,
        blocked: counters.blocked,
        jsHeapUsedMB: Math.round((heap / 1048576) * 10) / 10,
      };
    } catch (e) {
      this.stats.failed++;
      return {
        ok: false,
        error: e instanceof Error ? e.message : String(e),
        durationMs: Date.now() - started,
        requests: counters.requests,
        blocked: counters.blocked,
      };
    } finally {
      await page?.close().catch(() => undefined);
      await this.release(slot);
    }
  }
}

async function wireNetwork(cdp: CDPSession, c: { requests: number; blocked: number; inflight: number }) {
  await cdp.send("Network.enable");
  await cdp.send("Network.setBlockedURLs", { urls: BLOCKED_URL_PATTERNS });
  cdp.on("Network.requestWillBeSent", () => {
    c.requests++;
    c.inflight++;
  });
  cdp.on("Network.loadingFinished", () => {
    c.inflight = Math.max(0, c.inflight - 1);
  });
  cdp.on("Network.loadingFailed", (e) => {
    c.inflight = Math.max(0, c.inflight - 1);
    if (e.blockedReason) c.blocked++;
  });
}

/** Resolve once the network is idle and visible text has stopped changing. */
export async function waitForQuiet(page: Page, c: { inflight: number }, deadline: number, quietMs = 250): Promise<void> {
  let lastLen = -1;
  let stableSince = Date.now();
  while (Date.now() < deadline) {
    const len = await page
      .evaluate(() => (document.body ? document.body.innerText.length : 0))
      .catch(() => -1);
    const now = Date.now();
    if (len !== lastLen || c.inflight > 0) {
      lastLen = len;
      stableSince = now;
    } else if (now - stableSince >= quietMs) {
      return;
    }
    await new Promise((r) => setTimeout(r, 50));
  }
}
