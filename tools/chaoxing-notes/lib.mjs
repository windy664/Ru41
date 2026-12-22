// 学习通云笔记（noteyd.chaoxing.com）CDP 驱动库。
//
// 为什么需要浏览器：新版笔记正文走 ProseMirror + Yjs（ydoc），`createNote`
// 只收元数据，正文必须先经编辑器 websocket 同步，纯 HTTP 写入会报
// 「笔记内容未同步完整」。读接口（列表/详情）可以纯 HTTP。
//
// 依赖：Node >= 22（内置 WebSocket / fetch）、一个带学习通会话的 chromium
// （--remote-debugging-port），详见 README.md。
import fs from 'node:fs';

export const UA =
  'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36';

export async function connect({ cdp = 'http://127.0.0.1:9222', cookies, target } = {}) {
  const list = await (await fetch(cdp + '/json/list')).json();
  const page = target || list.find((t) => t.type === 'page');
  if (!page) throw new Error('没有可用的 CDP page target');
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((r, j) => {
    ws.onopen = r;
    ws.onerror = j;
  });

  let seq = 0;
  const pend = new Map();
  ws.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.id && pend.has(m.id)) {
      pend.get(m.id)(m);
      pend.delete(m.id);
    }
  };
  const send = (method, params = {}) =>
    new Promise((r) => {
      const id = ++seq;
      pend.set(id, r);
      ws.send(JSON.stringify({ id, method, params }));
    });
  const js = async (expr, timeoutMs = 45000) => {
    const r = await Promise.race([
      send('Runtime.evaluate', {
        expression: expr,
        awaitPromise: true,
        returnByValue: true,
      }),
      new Promise((_, rej) => setTimeout(() => rej(new Error('CDP evaluate timeout')), timeoutMs)),
    ]);
    if (r?.result?.exceptionDetails) {
      throw new Error(
        'JS: ' + (r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text),
      );
    }
    return r?.result?.result?.value;
  };
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  await send('Page.enable');
  await send('Network.enable');
  await send('Runtime.enable');
  await send('Emulation.setUserAgentOverride', { userAgent: UA });

  if (cookies) {
    const rows = JSON.parse(fs.readFileSync(cookies, 'utf8'));
    for (const c of rows) {
      await send('Network.setCookie', {
        name: c.name,
        value: c.value,
        url: undefined,
        domain: '.chaoxing.com',
        path: '/',
        secure: true,
        httpOnly: !!c.httpOnly,
        sameSite: 'Lax',
      });
    }
  }

  async function nav(url, wait = 6500) {
    await send('Page.navigate', { url });
    await sleep(wait);
  }

  async function apiGet(path) {
    const r = await js(
      `fetch('https://noteyd.chaoxing.com${path}',{credentials:'include',headers:{'X-Requested-With':'XMLHttpRequest'}}).then(async r=>({status:r.status,body:await r.text()}))`,
    );
    try {
      return JSON.parse(r.body);
    } catch {
      return { raw: r.body, status: r.status };
    }
  }
  async function apiPost(path, params) {
    const r = await js(
      `fetch('https://noteyd.chaoxing.com${path}',{method:'POST',credentials:'include',headers:{'X-Requested-With':'XMLHttpRequest','Content-Type':'application/x-www-form-urlencoded; charset=UTF-8'},body:new URLSearchParams(${JSON.stringify(params)})}).then(async r=>({status:r.status,body:await r.text()}))`,
    );
    try {
      return JSON.parse(r.body);
    } catch {
      return { raw: r.body, status: r.status };
    }
  }

  return { ws, send, js, sleep, nav, apiGet, apiPost, close: () => ws.close() };
}

/** 打开「新建笔记」编辑器，写入标题与正文并保存；返回 { cid } 或 { err }。 */
export async function createNote(cx, notebookCid, title, text, { editorWait = 6500 } = {}) {
  const { js, nav, sleep, send } = cx;
  const t0 = Date.now();
  await nav(
    `https://noteyd.chaoxing.com/pc/note_notebook/jumpToAddNote?notebookCid=${notebookCid}&showRichTextEidtor=1`,
    editorWait,
  );
  const ok = await js(`(()=>{const t=document.querySelector('textarea.noteTitle');if(!t)return false;
    t.focus();t.value=${JSON.stringify(title)};
    t.dispatchEvent(new Event('input',{bubbles:true}));
    t.dispatchEvent(new Event('change',{bubbles:true}));
    return true;})()`);
  if (!ok) return { err: 'no editor', ms: Date.now() - t0 };
  await js(`document.querySelector('.ProseMirror')?.focus()`);
  for (let i = 0; i < text.length; i += 3000) {
    await send('Input.insertText', { text: text.slice(i, i + 3000) });
    await sleep(120);
  }
  await sleep(1800);
  await js(`document.querySelector('#y-finish')?.click()`);
  for (let i = 0; i < 50; i++) {
    await sleep(400);
    const m = (await js('location.href')).match(/\/pc\/([0-9a-f-]{36})/);
    if (m) return { cid: m[1], ms: Date.now() - t0 };
  }
  return { err: 'timeout', url: await js('location.href'), ms: Date.now() - t0 };
}

/** 覆盖已有笔记正文（selectAll + insertText），返回是否留在详情页。 */
export async function updateNote(cx, cid, title, text, { editorWait = 6500 } = {}) {
  const { js, nav, sleep, send } = cx;
  await nav(`https://noteyd.chaoxing.com/pc/${cid}?isEdit=1&type=1`, editorWait);
  if (!(await js('!!document.querySelector(".ProseMirror")'))) {
    return { err: 'no editor' };
  }
  await js(`(()=>{const t=document.querySelector('textarea.noteTitle');if(t){t.focus();t.value=${JSON.stringify(title)};t.dispatchEvent(new Event('input',{bubbles:true}));t.dispatchEvent(new Event('change',{bubbles:true}));}})()`);
  await js(`document.querySelector('.ProseMirror')?.focus()`);
  await js(`document.execCommand('selectAll')`);
  for (let i = 0; i < text.length; i += 3000) {
    await send('Input.insertText', { text: text.slice(i, i + 3000) });
    await sleep(120);
  }
  await sleep(1800);
  await js(`document.querySelector('#y-finish')?.click()`);
  await sleep(6000);
  return { ok: true };
}
