// Runs against HTML emitted by canvas::document. No project source runs in Node.
const { chromium } = require(process.env.JWM_PLAYWRIGHT_CORE || 'playwright-core');

(async () => {
  const browser = await chromium.launch({
    executablePath: process.env.JWM_CHROMIUM_PATH,
    headless: true,
    args: ['--no-sandbox'],
  });
  try {
    const page = await browser.newPage();
    const requests = [];
    const errors = [];
    page.on('request', request => {
      if (!request.url().startsWith('file:')) requests.push(request.url());
    });
    page.on('pageerror', error => errors.push(error.message));
    await page.goto(new URL(process.argv[2], 'file:///').href);
    const frame = page.frameLocator('iframe');
    await frame.getByRole('heading', { name: 'Canvas runtime acceptance' }).waitFor();
    await frame.getByText('Count=0', { exact: true }).waitFor();
    await frame.getByRole('button', { name: 'Increase', exact: true }).click();
    await frame.getByText('Count=1', { exact: true }).waitFor();
    const boundary = await page.frames()[1].evaluate(async () => {
      let parentDenied = false;
      let fetchDenied = false;
      try { parent.document.body.dataset.modified = 'yes'; } catch { parentDenied = true; }
      try { await fetch('https://example.com/'); } catch { fetchDenied = true; }
      return {
        parentDenied,
        fetchDenied,
        rows: document.querySelectorAll('table tr').length,
        charts: document.querySelectorAll('canvas,svg').length,
      };
    });
    if (!boundary.parentDenied || !boundary.fetchDenied || boundary.rows < 2 || !boundary.charts) {
      throw new Error(`Canvas render or boundary failure ${JSON.stringify(boundary)}`);
    }
    if (requests.length || errors.length) {
      throw new Error(`Unexpected requests/errors ${JSON.stringify({ requests, errors })}`);
    }
    console.log(JSON.stringify({ interaction: 'Count=0 → Count=1', boundary, errors, requests }));
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
