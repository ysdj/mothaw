// Run with node --test tests/web-cdn.mjs. Exercise the embedded browser loader
// with a virtual clock, including links slower than a single CDN timeout.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { gzipSync } from 'node:zlib';
import { setImmediate } from 'node:timers/promises';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../ui/assets/authenticated.html', import.meta.url), 'utf8');
const shell = readFileSync(new URL('../ui/assets/index.html', import.meta.url), 'utf8');
const revision = 'a'.repeat(40);
const font = Uint8Array.of(0, 1, 0, 0);

async function openPage(locale, choice, authenticated) {
  const script = shell.split('<script type="module">')[1].split('</script>')[0];
  const element = { addEventListener() {}, setAttribute() {}, focus() {} };
  const form = { ...element, hidden: shell.includes('<form method="post" hidden>'), querySelector: () => element };
  const status = {};
  const document = {
    documentElement: {}, querySelector: () => form,
    getElementById: id => id === 'status' ? status : element,
  };
  const states = [form.hidden];
  await runInNewContext('(async () => {' + script + '})()', {
    document, navigator: { language: locale }, localStorage: { getItem: () => choice },
    location: { hash: '' }, URLSearchParams,
    startApp: authenticated ? () => states.push(form.hidden) : undefined,
  });
  return { states, hidden: form.hidden, status: status.textContent };
}

test('only anonymous visitors see the password field', async () => {
  assert.equal((await openPage('en-US', null, false)).hidden, false);
  assert.deepEqual((await openPage('zh-CN', null, true)).states, [true, true]);
});

test('loading follows the browser unless the user selected a language', async () => {
  for (const [locale, choice, expected] of [
    ['zh-TW', null, '正在加载…'], ['en-US', 'system', 'Loading…'],
    ['zh-CN', 'en', 'Loading…'], ['fr-FR', 'zh-Hans', '正在加载…'],
  ]) {
    assert.equal((await openPage(locale, choice, true)).status, expected);
  }
});

function loader(fetch, commit = revision) {
  let now = 0;
  const timers = new Map();
  const load = runInNewContext(source.replace('__YR_CDN_COMMIT__', commit) + '\nloadFont', {
    window: { DecompressionStream }, DecompressionStream, TransformStream, Response,
    AbortController, fetch, console: { warn() {}, error() {} },
    setTimeout(fn, ms) { timers.set(fn, now + ms); return fn; },
    clearTimeout(fn) { timers.delete(fn); },
  });
  return {
    load,
    async advance(ms) {
      await setImmediate();
      now += ms;
      for (const [fn, deadline] of timers) {
        if (deadline <= now) {
          timers.delete(fn);
          fn();
        }
      }
    },
    timers,
  };
}

test('versioned font comes from the same jsDelivr commit without credentials', async () => {
  const requests = [];
  const app = loader(async (url, options) => {
    requests.push([url, options.credentials, options.referrerPolicy]);
    return new Response(gzipSync(font));
  });
  assert.deepEqual(Array.from(await app.load()), [...font]);
  assert.deepEqual(requests, [[`https://cdn.jsdelivr.net/gh/ysdj/young-router@${revision}/NotoSansSC.ttf.gz`, 'omit', 'no-referrer']]);
  assert.equal(app.timers.size, 0);
});

test('origin fallback keeps making progress beyond 30 seconds after a CDN failure', async () => {
  let body;
  const app = loader(async (url, { signal }) => {
    if (url.startsWith('https:')) return new Response(null, { status: 503 });
    assert.equal(url, './NotoSansSC.ttf');
    return new Response(new ReadableStream({ start(controller) {
      body = controller;
      signal.addEventListener('abort', () => controller.error(signal.reason));
    }}));
  });
  const pending = app.load();
  await app.advance(20000);
  body.enqueue(font.slice(0, 2));
  await app.advance(20000);
  body.enqueue(font.slice(2));
  body.close();
  assert.deepEqual(Array.from(await pending), [...font]);
  assert.equal(app.timers.size, 0);
});

test('without a CDN, a stalled origin is cancelled', async () => {
  const requests = [];
  const app = loader((url, { signal }) => {
    requests.push(url);
    return new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason)));
  }, '');
  const pending = app.load();
  await app.advance(30000);
  assert.equal(await pending, null);
  assert.deepEqual(requests, ['./NotoSansSC.ttf']);
  assert.equal(app.timers.size, 0);
});
