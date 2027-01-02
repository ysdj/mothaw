// Run with node --test tests/web-cdn.mjs. Exercise the embedded browser loader
// with a virtual clock, including links slower than a single CDN timeout.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { setImmediate } from 'node:timers/promises';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../ui/assets/authenticated.html', import.meta.url), 'utf8');
const shell = readFileSync(new URL('../ui/assets/index.html', import.meta.url), 'utf8');
const revision = 'a'.repeat(40);
const font = Uint8Array.of(0, 1, 0, 0);

async function openPage(locale, choice, authenticated, { view, touch = false } = {}) {
  const script = shell.split('<script type="module">')[1].split('</script>')[0];
  let focused = false;
  const viewportStyle = new Map();
  const element = { addEventListener() {}, setAttribute() {}, focus() { focused = true; } };
  const form = { ...element, hidden: shell.includes('<form method="post" hidden>'), querySelector: () => element };
  const status = {};
  const document = {
    documentElement: { style: { setProperty: (key, value) => viewportStyle.set(key, value) } },
    querySelector: () => form,
    getElementById: id => id === 'status' ? status : element,
  };
  const states = [form.hidden];
  await runInNewContext('(async () => {' + script + '})()', {
    document, navigator: { language: locale }, localStorage: { getItem: () => choice },
    window: { visualViewport: view }, matchMedia: () => ({ matches: touch }),
    location: { hash: '' }, URLSearchParams,
    startApp: authenticated ? () => states.push(form.hidden) : undefined,
  });
  return { states, hidden: form.hidden, status: status.textContent, focused, viewportStyle };
}

test('only anonymous visitors see the password field', async () => {
  assert.equal((await openPage('en-US', null, false)).hidden, false);
  assert.deepEqual((await openPage('zh-CN', null, true)).states, [true, true]);
});

test('mobile sign-in waits for a tap before focusing the password', async () => {
  assert.equal((await openPage('en-US', null, false, { touch: true })).focused, false);
  assert.equal((await openPage('en-US', null, false)).focused, true);
});

test('the canvas and login follow the keyboard viewport without interfering with zoom', async () => {
  const listeners = new Map();
  const view = {
    height: 740, offsetTop: 0, scale: 1,
    addEventListener: (event, listener) => listeners.set(event, listener),
  };
  const { viewportStyle } = await openPage('en-US', null, true, { view, touch: true });
  assert.equal(viewportStyle.get('--view-height'), '740px');
  view.height = 410;
  view.offsetTop = 20;
  listeners.get('resize')();
  assert.equal(viewportStyle.get('--view-height'), '410px');
  assert.equal(viewportStyle.get('--view-top'), '20px');
  view.scale = 1.25;
  view.offsetTop = 75;
  listeners.get('scroll')();
  assert.equal(viewportStyle.get('--view-top'), '20px');
});

test('loading follows the browser unless the user selected a language', async () => {
  for (const [locale, choice, expected] of [
    ['zh-TW', null, '正在加载…'], ['en-US', 'system', 'Loading…'],
    ['zh-CN', 'en', 'Loading…'], ['fr-FR', 'zh-Hans', '正在加载…'],
  ]) {
    assert.equal((await openPage(locale, choice, true)).status, expected);
  }
});

function loader(fetch, commit = revision, window = { DecompressionStream }) {
  let now = 0;
  const timers = new Map();
  const progress = {value: 0};
  const percentage = {textContent: '0%'};
  const api = runInNewContext(source.replace('__YR_CDN_COMMIT__', commit) + '\n({loadFont, trackBody})', {
    window, DecompressionStream: window.DecompressionStream, TransformStream, Response,
    AbortController, fetch, console: { warn() {}, error() {} },
    progress, percentage,
    setTimeout(fn, ms) { timers.set(fn, now + ms); return fn; },
    clearTimeout(fn) { timers.delete(fn); },
  });
  return {
    load: api.loadFont,
    track: api.trackBody,
    progress, percentage,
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

test('the public font keeps its own CDN URL without a UI release or gzip streams', async () => {
  const requests = [];
  for (const [commit, window] of [[revision, { DecompressionStream }], ['', {}], [revision, {}]]) {
    const app = loader(async (url, options) => {
      requests.push(url);
      assert.equal(options.credentials, 'omit');
      assert.equal(options.referrerPolicy, 'no-referrer');
      return new Response(font);
    }, commit, window);
    assert.deepEqual(Array.from(await app.load()), [...font]);
    assert.equal(app.timers.size, 0);
  }
  assert.equal(requests.length, 3);
  assert.equal(new Set(requests).size, 1);
  assert.match(requests[0], /^https:\/\/cdn\.jsdelivr\.net\/gh\/ysdj\/mothaw@[a-f0-9]{40}\/ui\/assets\/NotoSansSC\.ttf$/);
});

test('a progressing CDN font download is not restarted at the origin after 30 seconds', async () => {
  let body;
  const requests = [];
  const app = loader(async (url, {signal}) => {
    requests.push(url);
    return new Response(new ReadableStream({start(controller) {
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
  assert.equal(requests.length, 1);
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

test('a stalled CDN font falls back to the origin with a separate idle timeout', async () => {
  const requests = [];
  const app = loader((url, { signal }) => {
    requests.push(url);
    return new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason)));
  }, '');
  const pending = app.load();
  await app.advance(30000);
  await app.advance(30000);
  assert.equal(await pending, null);
  assert.equal(requests.length, 2);
  assert.ok(requests[0].startsWith('https://cdn.jsdelivr.net/'));
  assert.equal(requests[1], './NotoSansSC.ttf');
  assert.equal(app.timers.size, 0);
});

test('loading bar always has a numeric percentage', () => {
  assert.ok(shell.includes('<progress id="progress" max="100" value="0"'));
  assert.ok(shell.includes('id="load-progress" hidden'));
  assert.ok(shell.includes('>0%</output>'));
  assert.ok(!source.includes("removeAttribute('value')"));
});

test('byte progress includes both downloads and reserves 100 percent for startup', async () => {
  const app = loader(() => {});
  let body;
  const response = new Response(new ReadableStream({start(controller) {body = controller;}}), {
    headers: {'content-length': '4'},
  });
  const result = new Response(app.track(response, 'wasm')).arrayBuffer();
  body.enqueue(font.slice(0, 2));
  await setImmediate();
  assert.equal(app.progress.value, 24);
  assert.equal(app.percentage.textContent, '24%');
  body.enqueue(font.slice(2));
  body.close();
  await result;
  assert.equal(app.progress.value, 49);
  await new Response(app.track(new Response(font), 'font')).arrayBuffer();
  assert.equal(app.progress.value, 99);
  await new Response(app.track(new Response(font), 'wasm')).arrayBuffer();
  assert.equal(app.progress.value, 99);
  assert.equal(app.percentage.textContent, '99%');
});

test('HTTP compression and unknown lengths wait for completion instead of overstating bytes', async () => {
  for (const headers of [{}, {'content-encoding': 'gzip', 'content-length': '1'}]) {
    const app = loader(() => {});
    let body;
    const response = new Response(new ReadableStream({start(controller) {body = controller;}}), {headers});
    const result = new Response(app.track(response, 'font')).arrayBuffer();
    body.enqueue(font);
    await setImmediate();
    assert.equal(app.progress.value, 0);
    body.close();
    await result;
    assert.equal(app.progress.value, 49);
  }
});

test('compressed downloads use the decoded length header for byte progress', async () => {
  const app = loader(() => {});
  let body;
  const response = new Response(new ReadableStream({start(controller) {body = controller;}}), {
    headers: {'content-encoding': 'gzip', 'content-length': '1', 'x-uncompressed-length': '4'},
  });
  const result = new Response(app.track(response, 'font')).arrayBuffer();
  body.enqueue(font.slice(0, 2));
  await setImmediate();
  assert.equal(app.progress.value, 24);
  body.enqueue(font.slice(2));
  body.close();
  await result;
  assert.equal(app.progress.value, 49);
});
