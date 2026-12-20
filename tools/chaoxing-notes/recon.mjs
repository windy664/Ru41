#!/usr/bin/env node
// 学习通云盘 / 复盘用探针：配额、上传、分享、限流。
// 与 cxnotes.mjs 共用 lib.mjs；写操作同样依赖 CDP 浏览器。
//
// 用法：node recon.mjs [--cookies c.json] [--cdp url] <命令>
import fs from 'node:fs';
import path from 'node:path';
import { connect, createNote } from './lib.mjs';

const argv = process.argv.slice(2);
const flags = {};
const pos = [];
for (let i = 0; i < argv.length; i++) {
  const a = argv[i];
  if (a.startsWith('--')) {
    const k = a.slice(2);
    const v = argv[i + 1] && !argv[i + 1].startsWith('--') ? argv[++i] : 'true';
    flags[k] = v;
  } else pos.push(a);
}
const cmd = pos[0];

const UA = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36';

function decodeHtml(s) {
  return s.replace(/&amp;/g, '&').replace(/&quot;/g, '"').replace(/&#39;/g, "'");
}

/** 跟随 cldisk 外链的 SSO 重定向链（HTTP 302 + 一段 JS 跳转），返回最终详情页 HTML。 */
async function resolveExternal(url) {
  const jar = {};
  const cookieHeader = () =>
    Object.entries(jar).map(([k, v]) => `${k}=${v}`).join('; ');
  let cur = url;
  let html = '';
  for (let i = 0; i < 8; i++) {
    const r = await fetch(cur, {
      redirect: 'manual',
      headers: { 'User-Agent': UA, Referer: 'https://pan-yz.cldisk.com/', ...(cookieHeader() ? { Cookie: cookieHeader() } : {}) },
    });
    for (const sc of r.headers.getSetCookie?.() || []) {
      const [kv] = sc.split(';');
      const idx = kv.indexOf('=');
      if (idx > 0) jar[kv.slice(0, idx)] = kv.slice(idx + 1);
    }
    if (r.status >= 300 && r.status < 400) {
      const loc = r.headers.get('location');
      if (!loc) break;
      cur = new URL(decodeHtml(loc), cur).toString();
      continue;
    }
    html = await r.text();
    const m = html.match(/el\.href = encodeURI\("([^"]+)"\)/);
    if (m) {
      cur = decodeHtml(m[1]);
      continue;
    }
    break;
  }
  return { html, finalUrl: cur, jar };
}


function loadCookies(file) {
  if (!file) return null;
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}
function cookieValue(rows, name) {
  return (rows || []).find((c) => c.name === name)?.value;
}
function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function browser() {
  const rows = loadCookies(flags.cookies);
  const cx = await connect({ cdp: flags.cdp, cookies: flags.cookies });
  return { cx, rows, puid: flags.puid || cookieValue(rows, '_uid') };
}
async function pan(cx) {
  await cx.nav('https://pan-yz.chaoxing.com/', 6000);
}
async function panToken(cx) {
  const j = await cx.js(`fetch('/api/token/uservalid',{credentials:'include'}).then(r=>r.text())`);
  const o = JSON.parse(j);
  if (!o._token) throw new Error('uservalid 失败: ' + j);
  return o._token;
}

async function panUpload(cx, puid, name, buf) {
  if (buf.length > 5 * 1024 * 1024) throw new Error('脚本限制 5MB，大文件请直接调 /upload');
  await pan(cx);
  const token = await panToken(cx);
  const b64 = buf.toString('base64');
  const out = await cx.js(`(async()=>{
    const bin=atob(${JSON.stringify(b64)});
    const arr=new Uint8Array(bin.length);
    for(let i=0;i<bin.length;i++) arr[i]=bin.charCodeAt(i);
    const fd=new FormData();
    fd.append('file', new File([arr], ${JSON.stringify(name)}, {type:'application/octet-stream'}));
    fd.append('puid', ${JSON.stringify(String(puid))});
    const r=await fetch('/upload?_from=mobilelearn&_token=${token}',{method:'POST',body:fd,credentials:'include'});
    return await r.text();
  })()`);
  let j;
  try {
    j = JSON.parse(out);
  } catch {
    throw new Error('上传响应不是 JSON: ' + out.slice(0, 200));
  }
  return j;
}

/** 从外链详情页 HTML 里取签名下载地址。 */
function extractDownloadUrl(html) {
  const m = html.match(/'download':\s*'(https:\/\/[^']+)'/);
  return m ? m[1] : null;
}

/** 匿名下载签名地址（必须带 cldisk Referer，否则 403）。 */
async function downloadSigned(url) {
  const r = await fetch(url, {
    headers: { 'User-Agent': UA, Referer: 'https://pan-yz.cldisk.com/' },
  });
  const buf = await r.arrayBuffer();
  return { status: r.status, buf: Buffer.from(buf) };
}

const TOKEN_CACHE = path.join(process.env.HOME || '.', '.cache/ru41/chaoxing-udvc3');
function readTokenCache() {
  try {
    return fs.readFileSync(TOKEN_CACHE, 'utf8').trim() || null;
  } catch {
    return null;
  }
}
function writeTokenCache(t) {
  fs.mkdirSync(path.dirname(TOKEN_CACHE), { recursive: true });
  fs.writeFileSync(TOKEN_CACHE, t, { mode: 0o600 });
}

/** 打开云盘 iframe（个人空间点「云盘」）。 */
async function openCldisk(cx, cdpBase) {
  await cx.nav('https://i.chaoxing.com/base?ws=1', 8000);
  for (let attempt = 0; attempt < 3; attempt++) {
    await cx.js(
      `(()=>{const e=[...document.querySelectorAll('[onclick*=setUrl]')].find(x=>/云盘/.test(x.getAttribute('name')||x.innerText));e&&e.click();return !!e})()`,
    );
    for (let i = 0; i < 20; i++) {
      await sleep(700);
      const targets = await (await fetch(cdpBase + '/json/list')).json();
      const ifr = targets.find((t) => t.url.includes('pan-yz.cldisk.com'));
      if (ifr) {
        await cx.nav(ifr.url, 9000);
        return true;
      }
    }
  }
  return false;
}

/** 通过「转发 → 复制链接」抓 udvc3_enc（云盘文件分享接口的会话令牌）。 */
async function captureUdvToken(cx, cdpBase) {
  if (!(await openCldisk(cx, cdpBase))) throw new Error('打不开云盘 iframe');
  const clicked = await cx.js(
    `(()=>{const e=[...document.querySelectorAll('[resid]')].find(x=>(x.innerText||'').trim()==='转发');if(!e)return false;e.click();return true})()`,
  );
  if (!clicked) throw new Error('云盘里没有文件可点「转发」');
  await sleep(2000);
  await cx.js(
    `(()=>{const els=[...document.querySelectorAll('*')].filter(e=>e.children.length===0&&(e.innerText||'').trim()==='复制链接');els[els.length-1]&&els[els.length-1].click()})()`,
  );
  await sleep(2000);
  const api = await cx.js(
    `(()=>{const rs=performance.getEntriesByType('resource').map(e=>e.name).filter(u=>u.includes('getCloudResourceUrl'));return rs[rs.length-1]||''})()`,
  );
  if (!api) throw new Error('没抓到 getCloudResourceUrl');
  const token = new URL(api).searchParams.get('udvc3_enc');
  if (!token) throw new Error('响应里没有 udvc3_enc');
  writeTokenCache(token);
  return token;
}

function cloudResourceUrl(token, encryptedId, objectId) {
  return (
    'https://sharewh.chaoxing.com/pc/forward/getCloudResourceUrl?crossOrigin=true' +
    `&resid=${encodeURIComponent(encryptedId)}&objectid=${encodeURIComponent(objectId)}` +
    `&udvc3_enc=${encodeURIComponent(token)}`
  );
}

async function main() {
  if (!cmd || cmd === 'help') {
    console.log(
      [
        '命令：',
        '  pan-quota                         云盘容量',
        '  pan-upload <file>                 上传文件（<=5MB），打印 objectId/resid/crc',
        '  pan-share <resid> [--password p]  创建分享，打印 weburl',
        '  note-share <cid>                  笔记分享，打印公开链接',
        '  cdn-check <objectId> [--ext txt]  匿名请求 ananas，确认是否公开',
        '  ext-resolve <外链> [--out file]   解析 cldisk external 链接并匿名下载',
        '  pool-token                        抓取云盘分享令牌 udvc3_enc（缓存）',
        '  pool-publish <file> [--out f]     上传→生成公开外链→匿名下载验证',
        '  rate-read [--n 30] [--conc 1]     读接口压测',
        '  rate-write [--n 20] [--gap 200]   建/删文件夹压测（会停在被限流）',
        '  note-rate [--n 10]                临时文件夹里建 N 篇笔记并删除',
      ].join('\n'),
    );
    return;
  }

  if (cmd === 'ext-resolve') {
    const url = pos[1];
    if (!url) throw new Error('用法: ext-resolve <cldisk external 链接> [--out file]');
    const { html, finalUrl } = await resolveExternal(url);
    const title = (html.match(/<title>([^<]*)<\/title>/) || [])[1] || '';
    console.log('final:', finalUrl.slice(0, 120));
    console.log('title:', title, '| html:', html.length + 'B');
    const dl = extractDownloadUrl(html);
    if (!dl) {
      console.log('未找到 download 字段');
      return;
    }
    console.log('download:', dl);
    const { status, buf } = await downloadSigned(dl);
    console.log('anonymous download:', status, buf.length + 'B');
    if (flags.out && status === 200) {
      fs.writeFileSync(flags.out, buf);
      console.log('saved', flags.out);
    }
    return;
  }

  if (cmd === 'cdn-check') {
    const id = pos[1];
    if (!id) throw new Error('用法: cdn-check <objectId>');
    const ext = flags.ext ? '.' + flags.ext : '';
    const urls = [
      `https://p.ananas.chaoxing.com/star3/origin/${id}${ext}`,
      `https://p.ananas.chaoxing.com/star4/${id}/origin${ext}`,
    ];
    for (const u of urls) {
      const r = await fetch(u);
      const b = await r.arrayBuffer();
      console.log(r.status, r.headers.get('content-type'), b.byteLength + 'B', u);
    }
    return;
  }

  const { cx, puid } = await browser();
  try {
    if (cmd === 'pan-quota') {
      await pan(cx);
      const q = await cx.js(`fetch('/pcuserpan/getCapacityInfo',{credentials:'include'}).then(r=>r.text())`);
      console.log(q);
      return;
    }

    if (cmd === 'pan-upload') {
      const file = pos[1];
      if (!file || !fs.existsSync(file)) throw new Error('用法: pan-upload <file>');
      const j = await panUpload(cx, puid, flags.name || path.basename(file), fs.readFileSync(file));
      console.log(JSON.stringify(j));
      return;
    }

    if (cmd === 'pool-token') {
      const t = await captureUdvToken(cx, flags.cdp || 'http://127.0.0.1:9222');
      console.log(t);
      return;
    }

    if (cmd === 'pool-publish') {
      const file = pos[1];
      if (!file || !fs.existsSync(file)) throw new Error('用法: pool-publish <file> [--token t] [--out f]');
      const cdp = flags.cdp || 'http://127.0.0.1:9222';
      let token = flags.token || readTokenCache();
      if (!token) token = await captureUdvToken(cx, cdp);
      const up = await panUpload(cx, puid, flags.name || path.basename(file), fs.readFileSync(file));
      if (!up.objectId || !up.data?.encryptedId) {
        throw new Error('上传响应缺 objectId/encryptedId: ' + JSON.stringify(up).slice(0, 200));
      }
      let api = await (await fetch(cloudResourceUrl(token, up.data.encryptedId, up.objectId))).text();
      let j;
      try {
        j = JSON.parse(api);
      } catch {
        j = { result: 0, raw: api.slice(0, 200) };
      }
      if (j.result !== 1) {
        token = await captureUdvToken(cx, cdp);
        api = await (await fetch(cloudResourceUrl(token, up.data.encryptedId, up.objectId))).text();
        j = JSON.parse(api);
      }
      if (j.result !== 1) throw new Error('生成外链失败: ' + api.slice(0, 300));
      console.log('objectId:', up.objectId, '| resid:', up.resid);
      console.log('external:', j.data);
      if (flags.out) {
        const { html } = await resolveExternal(j.data);
        const dl = extractDownloadUrl(html);
        if (!dl) throw new Error('外链页没有 download 字段');
        const { status, buf } = await downloadSigned(dl);
        console.log('download:', status, buf.length + 'B');
        if (status === 200) {
          fs.writeFileSync(flags.out, buf);
          console.log('saved', flags.out);
        }
      }
      return;
    }

    if (cmd === 'pan-share') {
      const resid = pos[1];
      if (!resid) throw new Error('用法: pan-share <resid> [--password p]');
      await pan(cx);
      const type = flags.password ? 'SHARE_WITH_PASSWORD' : 'SHARE_NORMAL';
      const params = new URLSearchParams({ resids: resid, type, vt: 'VT_FOREVER' });
      if (flags.password) params.set('pwd', flags.password);
      const out = await cx.js(
        `fetch('/share/create',{method:'POST',credentials:'include',headers:{'Content-Type':'application/x-www-form-urlencoded'},body:new URLSearchParams(${JSON.stringify(
          Object.fromEntries(params),
        )})}).then(r=>r.text())`,
      );
      console.log(out);
      const j = JSON.parse(out);
      if (j.data?.weburl) {
        const r = await fetch(j.data.weburl, { redirect: 'manual' });
        console.log('匿名访问:', r.status, r.headers.get('location') || '');
      }
      return;
    }

    if (cmd === 'note-share') {
      const cid = pos[1];
      if (!cid) throw new Error('用法: note-share <cid>');
      await cx.nav('https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest');
      const s = await cx.apiGet(`/pc/note_note/setNoteShareScope?noteCid=${cid}&shareScope=1`);
      if (s.result !== 1) throw new Error(JSON.stringify(s));
      const d = await cx.apiGet(`/pc/note_note/getNoteDetail?cid=${cid}&needCoopResource=0`);
      const url = d.msg?.note?.shareUrl;
      console.log(url);
      if (url) {
        const r = await fetch(url);
        const html = await r.text();
        console.log('匿名访问:', r.status, html.length + 'B');
      }
      return;
    }

    if (cmd === 'rate-read') {
      const n = Number(flags.n || 30);
      const conc = Number(flags.conc || 1);
      await cx.nav('https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest');
      let done = 0;
      let bad = 0;
      const lat = [];
      async function worker() {
        while (done < n) {
          done++;
          const t0 = Date.now();
          try {
            const j = await cx.apiGet(
              `/pc/note_notebook/getNotebooksLatest?querySubFolder=0&pageSize=10&_t=${Date.now()}`,
            );
            if (!j || j.result === 0 || /频繁|限流/.test(JSON.stringify(j))) bad++;
          } catch {
            bad++;
          }
          lat.push(Date.now() - t0);
        }
      }
      const t0 = Date.now();
      await Promise.all(Array.from({ length: conc }, worker));
      lat.sort((a, b) => a - b);
      const p = (q) => lat[Math.min(lat.length - 1, Math.floor(lat.length * q))];
      console.log(
        `n=${n} conc=${conc} ${((Date.now() - t0) / 1000).toFixed(1)}s p50=${p(0.5)}ms p95=${p(0.95)}ms bad=${bad}`,
      );
      return;
    }

    if (cmd === 'rate-write') {
      const n = Number(flags.n || 20);
      const gap = Number(flags.gap || 200);
      await cx.nav('https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest');
      let ok = 0;
      let firstFail = null;
      for (let i = 0; i < n; i++) {
        const cid = crypto.randomUUID();
        const j = await cx.apiPost('/pc/note_notebook/createNotebookLatest', {
          name: encodeURIComponent('ru41-rate'),
          notebookPCid: 'root',
          cid,
          sort: '9',
          _t: String(Date.now()),
        });
        if (!j.result) {
          firstFail = JSON.stringify(j);
          break;
        }
        ok++;
        await cx.apiPost('/pc/note_notebook/deleteNotebookInBulk', {
          notebookCids: cid,
          _t: String(Date.now()),
        });
        await sleep(gap);
      }
      console.log(`ok=${ok} failed=${firstFail ? 1 : 0}`, firstFail || '');
      return;
    }

    if (cmd === 'note-rate') {
      const n = Number(flags.n || 10);
      await cx.nav('https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest');
      const folder = crypto.randomUUID();
      const f = await cx.apiPost('/pc/note_notebook/createNotebookLatest', {
        name: encodeURIComponent('ru41-note-rate'),
        notebookPCid: 'root',
        cid: folder,
        sort: '8',
        _t: String(Date.now()),
      });
      if (!f.result) throw new Error('建文件夹失败: ' + JSON.stringify(f));
      await sleep(800);
      const cids = [];
      const t0 = Date.now();
      for (let i = 1; i <= n; i++) {
        const r = await createNote(cx, folder, 'ru41-rate-' + i, `第 ${i} 条速率测试，可删。`);
        if (!r.cid) {
          console.log(`#${i} FAIL`, JSON.stringify(r));
          break;
        }
        cids.push(r.cid);
        console.log(`#${i} ${(r.ms / 1000).toFixed(1)}s`);
      }
      console.log(`总计 ${cids.length} 篇 ${((Date.now() - t0) / 1000).toFixed(1)}s`);
      for (const c of cids) {
        await cx.apiPost('/pc/note_note/deleteNoteInBulk', { noteCids: c, _t: String(Date.now()) });
      }
      await cx.apiPost('/pc/note_notebook/deleteNotebookInBulk', {
        notebookCids: folder,
        _t: String(Date.now()),
      });
      return;
    }

    throw new Error('未知命令: ' + cmd);
  } finally {
    cx.close();
  }
}

main().catch((e) => {
  console.error(e.message || e);
  process.exit(1);
});
