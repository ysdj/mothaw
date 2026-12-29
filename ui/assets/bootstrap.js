const en = !navigator.language.toLowerCase().startsWith('zh');
const form = document.querySelector('form');
const password = document.getElementById('password');
const submit = form.querySelector('button');
const status = document.getElementById('status');
const error = document.getElementById('error');
const retry = document.getElementById('retry');
const progress = document.getElementById('progress');
const starting = en ? 'Checking access…' : '正在验证访问权限…';
if (en) {
  document.documentElement.lang = 'en';
  document.title = 'Young Router · Sign in';
  document.querySelector('h1').textContent = 'Young Router';
  form.querySelector('label').textContent = 'Web admin key';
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
      progress.hidden = false;
      progress.removeAttribute('value');
      status.textContent = en ? 'Loading interface code from CDN…' : '正在从 CDN 加载界面代码…';
      const [ui, compressed] = await Promise.all([
        Promise.race([import(base + 'young_router_ui.js'), timeout]),
        fetch(base + 'young_router_ui_bg.wasm.gz', {
          credentials: 'omit', referrerPolicy: 'no-referrer', signal: controller.signal,
        }),
      ]);
      if (!compressed.ok) throw new Error('CDN HTTP ' + compressed.status);
      const total = Number(compressed.headers.get('content-length')) || 0;
      progress.max = total || 1;
      let loaded = 0;
      const tracked = new TransformStream({
        transform(chunk, output) {
          loaded += chunk.byteLength;
          if (total) progress.value = loaded;
          const current = (loaded / 1048576).toFixed(1) + ' MB';
          const expected = total
            ? (total / 1048576).toFixed(1) + ' MB (' + Math.min(100, Math.floor(loaded * 100 / total)) + '%)'
            : '';
          status.textContent = en
            ? 'Downloading UI from CDN ' + current + (expected ? ' / ' + expected : '')
            : '正在从 CDN 下载界面 ' + current + (expected ? ' / ' + expected : '');
          output.enqueue(chunk);
        },
        flush() {
          progress.removeAttribute('value');
          status.textContent = en ? 'Starting interface…' : '正在启动界面…';
        },
      });
      const body = compressed.body.pipeThrough(tracked).pipeThrough(new DecompressionStream('gzip'));
      await Promise.race([ui.default({module_or_path: new Response(body, {
        headers: {'Content-Type': 'application/wasm'},
      })}), timeout]);
      return ui.start;
    } catch (cause) {
      controller.abort();
      console.warn('Loading Young Router from origin', cause);
    } finally {
      clearTimeout(timer);
    }
  }
  progress.hidden = false;
  progress.removeAttribute('value');
  status.textContent = en ? 'Loading interface from the original server…' : '正在从原站加载界面…';
  const [ui, wasm] = await Promise.all([
    import('./young_router_ui.js'), fetch('./young_router_ui_bg.wasm'),
  ]);
  await ui.default({module_or_path: wasm});
  return ui.start;
}

async function authenticate(path, params) {
  error.textContent = '';
  password.removeAttribute('aria-invalid');
  submit.disabled = true;
  try {
    const response = await fetch('/ipc/' + path, {
      method: 'POST', headers: {'Content-Type': 'application/json'},
      body: JSON.stringify(params), redirect: 'error',
    });
    if (response.status === 401) {
      status.textContent = '';
      if (path === 'web/login') {
        password.setAttribute('aria-invalid', 'true');
        error.textContent = en ? 'Incorrect web admin key.' : '网页管理密钥不正确。';
      }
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
    progress.hidden = true;
    status.textContent = '';
    error.textContent = en ? 'Unable to connect to the service.' : '无法连接管理服务。';
    retry.hidden = !form.hidden;
    return;
  } finally {
    submit.disabled = false;
  }

  form.hidden = true;
  status.textContent = en ? 'Loading management interface…' : '正在加载管理界面…';
  document.title = en ? 'Young Router' : '漾路由 · Young Router';
  try {
    const start = await loadUi();
    await start(document.getElementById('canvas'));
    document.getElementById('loading').remove();
  } catch (cause) {
    progress.hidden = true;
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
