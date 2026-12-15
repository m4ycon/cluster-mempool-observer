// Opens every page of the production build in a real browser. The unit tests
// never run the bundled code, so a build that crashes on load still passes them.

import { type Browser, chromium } from 'playwright-core';
import { preview, runnerImport } from 'vite';

const RENDER_TIMEOUT_MS = 5_000;

async function problemsOn(browser: Browser, url: string): Promise<string[]> {
  const page = await browser.newPage();
  const problems: string[] = [];
  page.on('pageerror', (error) => problems.push(error.message));
  // The router catches a page that throws, so the error only reaches the
  // console. What the browser logs by itself, like a failed request, has no args.
  page.on('console', (message) => {
    if (message.type() === 'error' && message.args().length > 0)
      problems.push(message.text());
  });

  await page.goto(url);
  await page
    .locator('#root > *')
    .first()
    .waitFor({ timeout: RENDER_TIMEOUT_MS })
    .catch(() => problems.push('the page stayed blank'));

  await page.close();
  return problems;
}

// Node cannot import the app's modules on its own: they rely on Vite for
// import.meta.env and for extensionless paths.
const {
  module: { WebRoutes },
} = await runnerImport<typeof import('../src/lib/routes')>(
  './src/lib/routes.ts',
);

const server = await preview();
const browser = await chromium.launch({ channel: 'chrome' });
let failedPages = 0;

try {
  const baseUrl = server.resolvedUrls?.local[0];
  for (const path of Object.values(WebRoutes)) {
    const problems = await problemsOn(browser, new URL(path, baseUrl).href);
    console.log(problems.length === 0 ? 'ok  ' : 'FAIL', path);
    for (const problem of problems) console.log(`     ${problem}`);
    if (problems.length > 0) failedPages += 1;
  }
} finally {
  await browser.close();
  await server.close();
}

if (failedPages > 0) throw new Error(`${failedPages} page(s) failed`);
