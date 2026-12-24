// Run after "hwaro build" with Playwright and Chromium installed:
// CHROMIUM_PATH=/usr/bin/chromium node tools/test-runtime.cjs
const assert = require("node:assert/strict");
const path = require("node:path");
const { chromium } = require("playwright");

async function check(page) {
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  await page.route("**/*", route => {
    const url = new URL(route.request().url());
    if (url.origin !== "https://docs.test") return route.abort();
    const file = url.pathname.endsWith("/") ? url.pathname + "index.html" : url.pathname;
    return route.fulfill({ path: path.join(__dirname, "../public", file) });
  });

  let requests = 0;
  let release;
  const pending = new Promise(resolve => { release = resolve; });
  await page.route("**/search.json", async route => {
    if (++requests === 1) return route.fulfill({ status: 503 });
    await pending;
    return route.fallback();
  });

  await page.goto("https://docs.test/guide/");
  assert.equal(await page.locator('script[src$="toc.js"], script[src$="codecopy.js"]').count(), 0);
  assert.equal(requests, 0);
  const input = page.locator("#searchInput");
  const results = page.locator("#searchResults");
  await page.keyboard.press("Control+k");
  await results.getByText(/unavailable/).waitFor();
  await input.fill("guide");
  assert.match(await results.innerText(), /retry/);
  await page.keyboard.press("Escape");

  // Reopen during a slow retry. Only the latest query should be rendered.
  await page.keyboard.press("Control+k");
  await input.fill("old");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Control+k");
  await input.fill("install install");
  release();
  await results.locator("li.active").waitFor();
  assert.equal(requests, 2);
  assert.equal(await results.locator("mark mark").count(), 0);
  assert.match(await results.locator("li.active").innerText(), /installation/i);
  await input.dispatchEvent("compositionstart");
  await input.fill("no-matches-yet");
  assert.equal(await results.locator("li.active").count(), 1);
  await input.dispatchEvent("compositionend");
  await results.getByText(/No matches/).waitFor();
  await input.fill("install");
  await page.keyboard.press("ArrowDown");
  assert.equal(await results.locator("li:nth-child(2).active").count(), 1);
  await page.keyboard.press("Escape");
  assert.equal(await results.locator("li").count(), 0);

  await page.goto("https://docs.test/guide/cli-options/");
  const rail = page.locator("#tocRail");
  await rail.locator("a.active").waitFor({ state: "attached" });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForSelector("#tocRail:not([open])");
  await rail.locator("summary").click();
  await rail.locator("a.active").waitFor();
  assert.equal(await rail.locator("a.active").count(), 1);

  await page.goto("https://docs.test/");
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.waitForSelector(".rv.pending", { state: "detached" });
  await page.evaluate(() => {
    navigator.clipboard.writeText = async text => { window.copiedText = text; };
  });
  await page.locator('input[value="txt"]').focus();
  await page.keyboard.press("ArrowRight");
  await page.locator(".sample-jsonl .code-copy").click();
  const copied = await page.evaluate(() => window.copiedText);
  assert.equal(copied.split("\n").length, 3);
  copied.split("\n").forEach(line => assert.ok(JSON.parse(line).url));
  assert.deepEqual(errors, []);
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    await check(await browser.newPage({ viewport: { width: 1440, height: 900 } }));
    console.log("Docs runtime checks passed");
  } finally {
    await browser.close();
  }
})();
