// Times zipdm against Chrome on the same files. Method: docs/speed.md.
//   cargo build --release -p zipdm-engine --example bench && node scripts/bench.mjs
// TRIALS (default 5), CHROME (path to Chrome), PUBLIC_URLS (space-separated; "none" skips them).
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { appendFileSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const MB = 1e6;
const TRIALS = Number(process.env.TRIALS || 5);
const ZIPDM = resolve('target/release/examples/bench' + (process.platform === 'win32' ? '.exe' : ''));
const CHROME = process.env.CHROME || {
  win32: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
  darwin: '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
}[process.platform] || 'google-chrome';
const PUBLIC = process.env.PUBLIC_URLS === 'none' ? [] : (process.env.PUBLIC_URLS || [
  'https://nodejs.org/dist/v22.11.0/node-v22.11.0.tar.gz',
  'https://proof.ovh.net/files/100Mb.dat',
  'https://ash-speed.hetzner.com/100MB.bin',
].join(' ')).split(' ');

const data = randomBytes(500 * MB);
// A local run gets ten minutes; a public one two, as a server may be slow to strangers.
let allowed = 600_000;
// The server's limits for the scenario being run: bytes a second for each connection and for all of them.
let limit = {};
let allFree = 0;

const server = createServer(async (request, response) => {
  const size = Number(request.url.split('/')[1]);
  const range = /^bytes=(\d+)-(\d*)$/.exec(request.headers.range || '');
  const from = range ? Number(range[1]) : 0;
  const to = range?.[2] ? Number(range[2]) + 1 : size;
  response.writeHead(range ? 206 : 200, {
    'Content-Type': 'application/octet-stream',
    'Content-Length': to - from,
    'Accept-Ranges': 'bytes',
    ETag: '"1"',
    ...(range && { 'Content-Range': `bytes ${from}-${to - 1}/${size}` }),
  });
  let free = performance.now();
  for (let at = from; at < to && !response.destroyed; at += 65536) {
    const chunk = data.subarray(at, Math.min(at + 65536, to));
    const now = performance.now();
    let when = now;
    // A late timer is made up for (up to 100 ms), or one connection loses line time that eight would not.
    if (limit.each) {
      when = Math.max(when, free);
      free = Math.max(free, now - 100) + chunk.length / limit.each * 1000;
    }
    if (limit.all) {
      when = Math.max(when, allFree);
      allFree = Math.max(allFree, now - 100) + chunk.length / limit.all * 1000;
    }
    if (when - now > 1) await sleep(when - now);
    if (!response.write(chunk) && !response.destroyed) await drained(response);
  }
  response.end();
});

// Resolves when the response can take more, or has closed.
const drained = (response) => new Promise((done) => {
  const both = () => {
    response.off('drain', both).off('close', both);
    done();
  };
  response.on('drain', both).on('close', both);
});

async function chrome(folder, urls) {
  const profile = mkdtempSync(join(tmpdir(), 'zipdm-chrome-'));
  const browser = spawn(CHROME, ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
    '--no-first-run', ...(process.getuid?.() === 0 ? ['--no-sandbox'] : [])], { stdio: 'ignore' });
  try {
    const port = join(profile, 'DevToolsActivePort');
    for (let i = 0; !existsSync(port) || !readFileSync(port, 'utf8').includes('\n'); i++) {
      if (i > 300) throw new Error('Chrome did not start');
      await sleep(100);
    }
    const [number, path] = readFileSync(port, 'utf8').split('\n');
    const socket = new WebSocket(`ws://127.0.0.1:${number}${path}`);
    await once(socket, 'open');
    let id = 0;
    const send = (method, params) => socket.send(JSON.stringify({ id: ++id, method, params }));
    let left = urls.length;
    const finished = new Promise((done, fail) => {
      socket.onmessage = ({ data }) => {
        const { method, params, error } = JSON.parse(data);
        if (error) fail(new Error(error.message));
        if (method !== 'Browser.downloadProgress') return;
        if (params.state === 'canceled') fail(new Error('Chrome cancelled a download'));
        if (params.state === 'completed' && --left === 0) done();
      };
      socket.onclose = () => fail(new Error('Chrome closed'));
    });
    send('Browser.setDownloadBehavior', { behavior: 'allowAndName', downloadPath: folder, eventsEnabled: true });
    await sleep(1000);
    const start = performance.now();
    for (const url of urls) send('Target.createTarget', { url });
    await within(finished);
    const seconds = (performance.now() - start) / 1000;
    socket.onclose = null;
    // Asked to close, so its helper processes stop writing to the profile before it is removed.
    send('Browser.close');
    await within(once(browser, 'exit'), 10_000).catch(() => {});
    return seconds;
  } finally {
    browser.kill();
    try {
      rmSync(profile, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
    } catch {
      // A leftover temporary profile doesn't change the timing.
    }
  }
}

async function zipdm(folder, urls, streams = 8, atOnce = 3) {
  const child = spawn(ZIPDM, [folder, streams, atOnce, ...urls], { stdio: ['ignore', 'pipe', 'inherit'] });
  let out = '';
  child.stdout.on('data', (chunk) => (out += chunk));
  try {
    const [code] = await within(once(child, 'close'));
    if (code !== 0) throw new Error(`exited with ${code}`);
    return Number(out);
  } finally {
    child.kill();
  }
}

async function within(promise, ms = allowed) {
  let timer;
  const late = new Promise((_, fail) => (timer = setTimeout(() => fail(new Error('timed out')), ms)));
  try {
    return await Promise.race([promise, late]);
  } finally {
    clearTimeout(timer);
  }
}

const hash = (bytes) => createHash('sha256').update(bytes).digest('hex');

// One timed run into a fresh folder, checking that every file arrived exactly.
async function timed(tool, urls, expected) {
  const folder = mkdtempSync(join(tmpdir(), 'zipdm-bench-'));
  try {
    const seconds = await tool(folder, urls).catch((error) => {
      throw new Error(`${tool === chrome ? 'Chrome' : 'zipdm'} ${error.message}`);
    });
    const got = readdirSync(folder).filter((name) => name !== '.state')
      .map((name) => hash(readFileSync(join(folder, name)))).sort();
    if (expected.length === 0) expected.push(...got);
    if (got.length !== urls.length || got.join() !== expected.join()) throw new Error('files differ');
    return seconds;
  } finally {
    rmSync(folder, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
}

// Median seconds of each tool, taking turns at going first so that neither gets the warmer server.
async function compare(tools, urls, expected = []) {
  const times = tools.map(() => []);
  for (let trial = 0; trial < TRIALS; trial++) {
    const order = tools.map((_, i) => i);
    if (trial % 2) order.reverse();
    for (const i of order) times[i].push(await timed(tools[i], urls, expected));
  }
  return times.map((t) => t.sort((a, b) => a - b)[Math.floor(t.length / 2)]);
}

function report(line) {
  console.log(line);
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, line + '\n');
}

server.listen(0, '127.0.0.1');
await once(server, 'listening');
const local = (size, count = 1) =>
  Array.from({ length: count }, (_, i) => `http://127.0.0.1:${server.address().port}/${size}/file${i}.bin`);
const wanted = (size, count = 1) => Array(count).fill(hash(data.subarray(0, size)));

const scenarios = [
  ['500 MB, no limit', {}, 500 * MB, 1],
  ['50 MB, 5 MB/s per connection', { each: 5 * MB }, 50 * MB, 1],
  ['50 MB, 10 MB/s line', { all: 10 * MB }, 50 * MB, 1],
  ['6 × 20 MB, 5 MB/s per connection, 40 MB/s line', { each: 5 * MB, all: 40 * MB }, 20 * MB, 6],
];

report(`## zipdm against Chrome (${process.platform}, median of ${TRIALS}, seconds)\n`);
report('| Files | zipdm | Chrome |\n| --- | --- | --- |');
for (const [name, limits, size, count] of scenarios) {
  limit = limits;
  const [z, c] = await compare([zipdm, chrome], local(size, count), wanted(size, count));
  report(`| ${name} | ${z.toFixed(2)} | ${c.toFixed(2)} |`);
}
const sweep = async (title, values, run, rows) => {
  report(`\n| ${title} | ${values.join(' | ')} |\n| --- |${' --- |'.repeat(values.length)}`);
  for (const [name, limits, urls, expected] of rows) {
    limit = limits;
    try {
      const times = await compare(values.map(run), urls, expected);
      report(`| ${name} | ${times.map((t) => t.toFixed(2)).join(' | ')} |`);
    } catch (error) {
      if (!PUBLIC.includes(name)) throw error;
      report(`| ${name} | not measured: ${error.message} |`);
    }
  }
};
const rows = scenarios.slice(0, 3).map(([name, limits, size]) => [name, limits, local(size), wanted(size)]);
const streams = (n) => (folder, urls) => zipdm(folder, urls, n);
await sweep('Streams per file', [1, 2, 4, 8, 16], streams, rows);
// Slow connections on a fast line, so that one file at a time leaves most of the line idle.
await sweep('Files at once', [1, 3, 6], (n) => (folder, urls) => zipdm(folder, urls, 8, n),
  [['6 × 20 MB, 1 MB/s per connection, 40 MB/s line', { each: MB, all: 40 * MB }, local(20 * MB, 6), wanted(20 * MB, 6)]]);

// Real servers go last, so that trouble with one doesn't hold up the rest.
allowed = 120_000;
limit = {};
if (PUBLIC.length) report('\n| Public file | zipdm | Chrome |\n| --- | --- | --- |');
const reached = [];
for (const url of PUBLIC) {
  try {
    const [z, c] = await compare([zipdm, chrome], [url]);
    report(`| ${url} | ${z.toFixed(2)} | ${c.toFixed(2)} |`);
    reached.push(url);
  } catch (error) {
    report(`| ${url} | not measured: ${error.message} | |`);
  }
}

await sweep('Streams per file, public', [1, 4, 8, 16], streams, reached.slice(0, 1).map((url) => [url, {}, [url], []]));

server.close();
