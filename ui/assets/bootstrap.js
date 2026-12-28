const en = !navigator.language.toLowerCase().startsWith('zh');
const form = document.querySelector('form');
const password = document.getElementById('password');
const submit = form.querySelector('button');
const status = document.getElementById('status');
const error = document.getElementById('error');
const retry = document.getElementById('retry');
const starting = en ? 'Starting Young Router…' : '正在启动管理界面…';
if (en) {
  document.documentElement.lang = 'en';
  document.title = document.querySelector('h1').textContent = 'Young Router';
  form.querySelector('label').textContent = 'Admin password';
  submit.textContent = 'Sign in';
  retry.textContent = 'Retry';
  status.textContent = starting;
}

const cdnCommit = '__YR_CDN_COMMIT__';

async function loadUi() {
  if (/^[a-f0-9]{40}$/i.test(cdnCommit) && 'DecompressionStream' in window) {
    const base = 'https://cdn.jsdelivr.net/gh/ysdj/young-router@' + cdnCommit + '/';
    const controller = new AbortController();
    const timeout = new Promise((_, reject) => {
      controller.signal.addEventListener('abort', () => reject(controller.signal.reason));
    });
    const timer = setTimeout(() => controller.abort(), 30000);
    try {
      const [ui, compressed] = await Promise.all([
        Promise.race([import(base + 'young_router_ui.js'), timeout]),
        fetch(base + 'young_router_ui_bg.wasm.gz', {
          credentials: 'omit', referrerPolicy: 'no-referrer', signal: controller.signal,
        }),
      ]);
      if (!compressed.ok) throw new Error('CDN HTTP ' + compressed.status);
      const body = compressed.body.pipeThrough(new DecompressionStream('gzip'));
      await ui.default({module_or_path: new Response(body, {
        headers: {'Content-Type': 'application/wasm'},
      })});
      return ui.start;
    } catch (cause) {
      controller.abort();
      console.warn('Loading Young Router from origin', cause);
    } finally {
      clearTimeout(timer);
    }
  }
  const [ui, wasm] = await Promise.all([
    import('./young_router_ui.js'), fetch('./young_router_ui_bg.wasm'),
  ]);
  await ui.default({module_or_path: wasm});
  return ui.start;
}

async function authenticate(path, params) {
  error.textContent = '';
  submit.disabled = true;
  try {
    const response = await fetch('/ipc/' + path, {
      method: 'POST', headers: {'Content-Type': 'application/json'},
      body: JSON.stringify(params), redirect: 'error',
    });
    if (response.status === 401) {
      status.textContent = '';
      if (path === 'web/login') error.textContent = en ? 'Incorrect password.' : '密码错误。';
      if (path === 'web/launch') error.textContent = en ? 'The launch link has expired.' : '启动链接已失效。';
      form.hidden = false;
      password.focus();
      return;
    }
    if (response.status === 429) {
      error.textContent = en ? 'Too many requests. Try again later.' : '请求频繁，请稍后重试。';
      status.textContent = '';
      retry.hidden = !form.hidden;
      return;
    }
    if (!response.ok || !(await response.json()).ok) throw new Error();
  } catch {
    status.textContent = '';
    error.textContent = en ? 'Unable to connect to the service.' : '无法连接管理服务。';
    retry.hidden = !form.hidden;
    return;
  } finally {
    submit.disabled = false;
  }

  form.hidden = true;
  status.textContent = starting;
  try {
    const start = await loadUi();
    await start(document.getElementById('canvas'));
    document.getElementById('loading').remove();
  } catch (cause) {
    console.error(cause);
    status.textContent = '';
    error.textContent = en ? 'Unable to start. Check WebGPU or WebGL2 support.' : '启动失败，请检查浏览器是否支持 WebGPU 或 WebGL2。';
    retry.hidden = false;
  }
}

retry.addEventListener('click', () => location.reload());
form.addEventListener('submit', event => {
  event.preventDefault();
  if (submit.disabled) return;
  authenticate('web/login', {password: password.value});
  password.value = '';
});
const launch = new URLSearchParams(location.hash.slice(1)).get('launch');
if (launch !== null) history.replaceState(null, '', location.pathname + location.search);
await (launch ? authenticate('web/launch', {launch}) : authenticate('hello', {}));
