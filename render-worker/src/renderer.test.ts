import { test } from "node:test";
import assert from "node:assert/strict";
import { RenderPool } from "./renderer.js";

const SPA = `<!doctype html><html><head><title>Loading...</title></head><body>
<div id="root"></div><noscript>You need to enable JavaScript to run this app.</noscript>
<img src="/hero.png">
<script>
  setTimeout(function () {
    var a = document.createElement("article");
    a.innerHTML = "<h1>Rendered title</h1><p>Content that only exists after JavaScript runs.</p>" +
      "<a href='/p/2'>Next page</a>";
    document.getElementById("root").appendChild(a);
    document.title = "Rendered title";
  }, 150);
</script></body></html>`;

test("renders client-side content from supplied HTML without refetching", async () => {
  const pool = new RenderPool({
    concurrency: 1,
    pagesPerContext: 10,
    maxQueue: 4,
    executablePath: process.env.CHROME_PATH || undefined,
  });
  await pool.start();
  try {
    // The host does not exist: the only way this works is if the main
    // document is served from `html` and nothing hits the network.
    const r = await pool.render({ url: "http://spa.invalid/p/1", html: SPA, timeoutMs: 5000 });
    assert.equal(r.ok, true, r.error);
    assert.match(r.html!, /Content that only exists after JavaScript runs/);
    assert.match(r.html!, /href="\/p\/2"/);
    assert.ok((r.textLength ?? 0) > 40);
    assert.ok(r.blocked >= 1, "image request should be blocked");
  } finally {
    await pool.stop();
  }
});
