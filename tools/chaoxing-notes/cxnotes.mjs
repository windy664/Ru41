#!/usr/bin/env node
// 学习通云笔记命令行：把本地 md 目录镜像成「笔记本 + 笔记」，或反向导出。
//
// 用法：
//   node cxnotes.mjs [--cookies cookies.json] [--cdp http://127.0.0.1:9222] [--state state.json] <命令>
//
// 命令见 README.md。写操作依赖一个已登录学习通的 chromium（CDP），因为正文必须
// 经编辑器 ydoc 同步；读操作走 HTTP。
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { connect, createNote, updateNote } from './lib.mjs';
import { encryptText, decryptText, isEncrypted, opaqueTitle, encodeName, decodeName, isEncodedName } from './enc.mjs';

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
const stateFile = flags.state || 'chaoxing-notes.state.json';

const cx = await connect({ cdp: flags.cdp, cookies: flags.cookies });
const { js, nav, sleep, apiGet, apiPost, close } = cx;

function die(msg) {
  console.error(msg);
  close();
  process.exit(1);
}

function decodeEntities(s) {
  return s
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&apos;/g, "'")
    .replace(/&#39;/g, "'")
    .replace(/&nbsp;/g, ' ')
    .replace(/&amp;/g, '&');
}

/** 乱码模式下把文件名/标题还原；不认识的保持原样。 */
function maybeDecode(s) {
  if (!isEncodedName(s)) return s;
  try {
    return decodeName(s);
  } catch {
    return s;
  }
}

function loadState() {
  try {
    return JSON.parse(fs.readFileSync(stateFile, 'utf8'));
  } catch {
    return { folders: {}, notes: {} };
  }
}
function saveState(s) {
  fs.writeFileSync(stateFile, JSON.stringify(s, null, 2));
}

async function listFolders(parentCid) {
  const q =
    parentCid === 'root'
      ? '/pc/note_notebook/getNotebooksLatest?querySubFolder=0&pageSize=200'
      : `/pc/note_notebook/getNotebooksLatest?querySubFolder=1&notebookCid=${parentCid}&pageSize=200`;
  const j = await apiGet(q);
  return j.msg?.list || [];
}

async function ensureFolder(name, parentCid, { state, rel } = {}) {
  const list = await listFolders(parentCid);
  const hit = list.find((x) => x.name === name);
  if (hit) {
    if (state && rel) state.folders[rel] = hit.cid;
    return hit.cid;
  }
  const cid = crypto.randomUUID();
  let j = null;
  for (let attempt = 0; attempt < 4; attempt++) {
    j = await apiPost('/pc/note_notebook/createNotebookLatest', {
      name: encodeURIComponent(name),
      notebookPCid: parentCid,
      cid,
      sort: '1',
      _t: String(Date.now()),
    });
    if (j.result) break;
    if (!/父文件夹不存在/.test(JSON.stringify(j))) break;
    await sleep(2500); // 父文件夹刚建好时服务端可能还没索引到
  }
  if (!j || !j.result) throw new Error(`建文件夹失败 ${name}: ${JSON.stringify(j)}`);
  await sleep(500);
  const again = await listFolders(parentCid);
  const found = again.find((x) => x.name === name);
  const finalCid = found ? found.cid : cid;
  if (state && rel) state.folders[rel] = finalCid;
  return finalCid;
}

function sanitizeTitle(s) {
  return s.replace(/[\r\n\t]+/g, ' ').trim().slice(0, 80) || 'untitled';
}

function stripFrontmatter(s) {
  if (s.startsWith('---')) {
    const i = s.indexOf('\n---', 3);
    if (i > 0) {
      const j = s.indexOf('\n', i + 4);
      return j > 0 ? s.slice(j + 1) : s.slice(i + 4);
    }
  }
  return s;
}

function walk(dir) {
  const out = [];
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    if (e.name.startsWith('.')) continue;
    const full = path.join(dir, e.name);
    if (e.isDirectory()) out.push(...walk(full));
    else if (e.name.endsWith('.md')) out.push(full);
  }
  return out;
}

async function main() {
  if (!cmd || cmd === 'help' || flags.help) {
    console.log(fs.readFileSync(new URL('./README.md', import.meta.url), 'utf8'));
    return;
  }

  await nav('https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest');
  if ((await js('document.title')).includes('登录')) die('会话无效：先按 README 导出 cookies 并启动 chromium');

  if (cmd === 'ls') {
    const cid = pos[1] || 'root';
    for (const x of await listFolders(cid)) {
      console.log(JSON.stringify({ name: x.name, cid: x.cid, pid: x.pid, count: x.count }));
    }
    return;
  }

  if (cmd === 'tree') {
    async function rec(cid, depth, prefix) {
      const folders = await listFolders(cid);
      for (const f of folders) {
        const nb = await apiGet('/pc/note_notebook/getNotebook?cid=' + f.cid);
        const count = nb.msg?.notebook?.note_count ?? f.count;
        console.log(`${prefix}${f.name}  [${count}]  ${f.cid}`);
        if (depth > 0) await rec(f.cid, depth - 1, prefix + '  ');
      }
    }
    await rec('root', Number(flags.depth ?? 5), '');
    return;
  }

  if (cmd === 'push') {
    const dir = pos[1];
    if (!dir || !fs.existsSync(dir)) die('用法: push <dir> [--name 根文件夹名] [--state state.json]');
    const rootName = flags.name || path.basename(path.resolve(dir));
    const display = (s) => (flags.moji ? encodeName(s) : s);
    const state = loadState();
    const rootCid = await ensureFolder(display(rootName), 'root', { state, rel: rootName });
    state.folders[rootName] = rootCid;
    saveState(state);
    console.log('根文件夹:', rootName, '->', display(rootName), rootCid);

    const files = walk(dir).sort();
    // 先建目录树（父目录先于子目录）
    const dirs = [...new Set(files.map((f) => path.dirname(path.relative(dir, f))))]
      .filter((d) => d !== '.')
      .sort((a, b) => a.split(path.sep).length - b.split(path.sep).length);
    for (const d of dirs) {
      const parts = d.split(path.sep);
      let parent = state.folders[rootName];
      for (let i = 0; i < parts.length; i++) {
        const rel = [rootName, ...parts.slice(0, i + 1)].join('/');
        if (state.folders[rel]) {
          parent = state.folders[rel];
          continue;
        }
        parent = await ensureFolder(display(parts[i]), parent, { state, rel });
        saveState(state);
        console.log('目录:', rel, parent);
        await sleep(200);
      }
    }

    let i = 0;
    for (const f of files) {
      i++;
      const relLocal = path.relative(dir, f);
      const rel = [rootName, ...relLocal.split(path.sep)].join('/');
      const notebookCid = state.folders[[rootName, path.dirname(relLocal)].join('/')] || rootCid;
      const body = stripFrontmatter(fs.readFileSync(f, 'utf8')).slice(0, 120000);
      const hash = crypto.createHash('sha1').update(body).digest('hex');
      let title = sanitizeTitle(path.basename(f, '.md'));
      if (flags.moji) title = encodeName(title.slice(0, 40));
      else if (flags.opaque) title = opaqueTitle(title);
      let payload = body;
      const encMode = flags.encrypt ? (flags.cjk ? 'cjk' : 'gcm') : false;
      if (encMode) {
        payload = encryptText(body, undefined, { cjk: encMode === 'cjk' });
        if (payload.length > 300000) {
          console.log(`[${i}/${files.length}] FAIL`, rel, '加密后超出单笔记长度限制，需分片');
          continue;
        }
      }
      const prev = state.notes[rel];
      const prevMode = prev ? (prev.enc === true ? 'gcm' : prev.enc || false) : false;
      if (prev && prev.hash === hash && prevMode === encMode) {
        console.log(`[${i}/${files.length}] skip`, rel);
        continue;
      }
      let res;
      try {
        if (prev && prev.cid) {
          res = await updateNote(cx, prev.cid, title, payload);
          if (!res.err) res = { cid: prev.cid, updated: true };
        } else {
          res = await createNote(cx, notebookCid, title, payload);
          if (res.err) {
            await sleep(1500);
            res = await createNote(cx, notebookCid, title, payload);
          }
        }
      } catch (e) {
        res = { err: String(e) };
        try {
          await nav('https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest', 2500);
        } catch {}
      }
      if (!res.cid) {
        console.log(`[${i}/${files.length}] FAIL`, rel, JSON.stringify(res));
        state.failed = state.failed || [];
        state.failed.push({ rel, at: Date.now(), err: res });
      } else {
        state.notes[rel] = { cid: res.cid, title, notebook: notebookCid, hash, enc: encMode, at: Date.now() };
        console.log(`[${i}/${files.length}]`, res.updated ? 'UPD ' : 'OK  ', rel, res.cid);
      }
      saveState(state);
      await sleep(300);
    }
    return;
  }

  if (cmd === 'pull') {
    const cid = pos[1];
    const out = flags.out || path.join('notes-export', cid || 'root');
    if (!cid) die('用法: pull <文件夹cid> --out <目录>');
    fs.mkdirSync(out, { recursive: true });
    async function rec(folderCid, dir) {
      const notes = await apiGet(
        `/pc/note_note/myNotesLatest?notebookCid=${folderCid}&kw=&offsetValue=&top=0&maxW=80&pageSize=200&showCollection=0&searchType=0&_t=1`,
      );
      for (const n of notes.msg?.list || []) {
        const d = await apiGet(`/pc/note_note/getNoteDetail?cid=${n.cid}&needCoopResource=0`);
        const note = d.msg?.note;
        if (!note) continue;
        const name = sanitizeTitle(maybeDecode(note.title)) + '.md';
        const raw = note.content || '';
        fs.writeFileSync(path.join(dir, name), isEncrypted(raw) ? decryptText(raw) : decodeEntities(raw));
        console.log('saved', path.join(dir, name));
        await sleep(120);
      }
      for (const f of await listFolders(folderCid)) {
        const sub = path.join(dir, sanitizeTitle(maybeDecode(f.name)));
        fs.mkdirSync(sub, { recursive: true });
        await rec(f.cid, sub);
      }
    }
    await rec(cid, out);
    return;
  }

  if (cmd === 'share') {
    const cid = pos[1];
    if (!cid) die('用法: share <笔记cid> [--scope 1]');
    const scope = flags.scope || '1';
    const r = await apiGet(`/pc/note_note/setNoteShareScope?noteCid=${cid}&shareScope=${scope}`);
    if (r.result !== 1) die('设置分享失败: ' + JSON.stringify(r));
    const d = await apiGet(`/pc/note_note/getNoteDetail?cid=${cid}&needCoopResource=0`);
    console.log(d.msg?.note?.shareUrl || '(没有 shareUrl)');
    return;
  }

  if (cmd === 'note') {
    const cid = pos[1];
    if (!cid) die('用法: note <笔记cid>');
    const d = await apiGet(`/pc/note_note/getNoteDetail?cid=${cid}&needCoopResource=0`);
    const n = d.msg?.note;
    if (!n) die('读取失败');
    console.log('#', n.title, '\n');
    const raw = n.content || '';
    console.log(isEncrypted(raw) ? decryptText(raw) : decodeEntities(raw));
    return;
  }

  if (cmd === 'rm-note' || cmd === 'rm-folder') {
    const ids = pos.slice(1);
    if (!ids.length) die('用法: rm-note <cid...> | rm-folder <cid...>');
    const endpoint = cmd === 'rm-note' ? '/pc/note_note/deleteNoteInBulk' : '/pc/note_notebook/deleteNotebookInBulk';
    const key = cmd === 'rm-note' ? 'noteCids' : 'notebookCids';
    const r = await apiPost(endpoint, { [key]: ids.join(','), _t: String(Date.now()) });
    console.log(JSON.stringify(r));
    return;
  }

  die('未知命令: ' + cmd);
}

try {
  await main();
} finally {
  close();
}
