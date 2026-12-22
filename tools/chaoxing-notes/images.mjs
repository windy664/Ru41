#!/usr/bin/env node
// 加密图片管线（第一步：扫描 + 加密 + 上传云盘 + manifest）
// 用法：node images.mjs --cookies c.json push <vaultDir>
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { loadKey } from './enc.mjs';

const argv = process.argv.slice(2);
const flags = {};
const pos = [];
for (let i = 0; i < argv.length; i++) {
  const a = argv[i];
  if (a.startsWith('--')) {
    const k = a.slice(2);
    flags[k] = argv[i + 1] && !argv[i + 1].startsWith('--') ? argv[++i] : 'true';
  } else pos.push(a);
}
const cmd = pos[0];
const STATE = path.join(process.env.HOME, '.local/state/ru41/chaoxing-images.json');
const UA = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36';
const MAGIC = 'RU41IMG1';

function cookiesHeader(file) {
  const rows = JSON.parse(fs.readFileSync(file, 'utf8'));
  return rows.map((c) => `${c.name}=${c.value}`).join('; ');
}
function loadState() {
  try {
    return JSON.parse(fs.readFileSync(STATE, 'utf8'));
  } catch {
    return { images: {} };
  }
}
function saveState(s) {
  fs.mkdirSync(path.dirname(STATE), { recursive: true });
  fs.writeFileSync(STATE, JSON.stringify(s, null, 2));
}
function imageId(buf, key) {
  return crypto.createHmac('sha256', key).update(buf).digest('hex').slice(0, 16);
}
function encryptImage(buf, key) {
  const nonce = crypto.randomBytes(12);
  const c = crypto.createCipheriv('aes-256-gcm', key, nonce);
  const ct = Buffer.concat([c.update(buf), c.final()]);
  return Buffer.concat([Buffer.from(MAGIC), nonce, c.getAuthTag(), ct]);
}
const IMG_RE = /!\[\[([^\]]+\.(?:png|jpe?g|gif|webp|svg))\]\]|!\[[^\]]*\]\(([^)]+\.(?:png|jpe?g|gif|webp|svg))\)/gi;

function referencedImages(root) {
  const out = new Set();
  for (const f of walk(root)) {
    if (!f.endsWith('.md')) continue;
    const s = fs.readFileSync(f, 'utf8');
    for (const m of s.matchAll(IMG_RE)) out.add(m[1] || m[2]);
  }
  return [...out];
}
function walk(dir) {
  const out = [];
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    if (e.name.startsWith('.')) continue;
    const full = path.join(dir, e.name);
    if (e.isDirectory()) out.push(...walk(full));
    else out.push(full);
  }
  return out;
}

async function main() {
  if (cmd !== 'push') {
    console.log('用法: images.mjs --cookies c.json push <vaultDir>');
    return;
  }
  const root = pos[1];
  if (!root) throw new Error('缺少 vaultDir');
  const cookie = cookiesHeader(flags.cookies);
  const key = loadKey();
  const state = loadState();

  const tok = await (
    await fetch('https://pan-yz.chaoxing.com/api/token/uservalid', {
      headers: { Cookie: cookie, 'User-Agent': UA },
    })
  ).json();
  if (!tok._token) throw new Error('云盘 token 获取失败: ' + JSON.stringify(tok));
  const puid = (JSON.parse(fs.readFileSync(flags.cookies, 'utf8')).find((c) => c.name === '_uid') || {}).value;
  if (!puid) throw new Error('cookies 里没有 _uid');

  const refs = referencedImages(root);
  console.log('引用图片:', refs.length);
  let uploaded = 0,
    skipped = 0,
    missing = 0;
  for (const ref of refs) {
    const rel = ref.replace(/^\.\//, '');
    const full = path.join(root, rel);
    if (!fs.existsSync(full)) {
      missing++;
      console.log('missing', ref);
      continue;
    }
    const buf = fs.readFileSync(full);
    const id = imageId(buf, key);
    if (state.images[id]) {
      skipped++;
      continue;
    }
    const enc = encryptImage(buf, key);
    const fd = new FormData();
    fd.append('file', new Blob([enc]), `ru41img-${id}.bin`);
    fd.append('puid', puid);
    const r = await fetch(`https://pan-yz.chaoxing.com/upload?_from=mobilelearn&_token=${tok._token}`, {
      method: 'POST',
      headers: { Cookie: cookie, 'User-Agent': UA },
      body: fd,
    });
    const raw = await r.text();
    const j = JSON.parse(raw);
    const mResid = raw.match(/"resid":(\d+)/);
    const residStr = mResid ? mResid[1] : null;
    if (!j.result) {
      console.log('FAIL', ref, JSON.stringify(j).slice(0, 150));
      continue;
    }
    state.images[id] = {
      name: path.basename(rel),
      size: buf.length,
      sha256: crypto.createHash('sha256').update(buf).digest('hex'),
      objectId: j.objectId,
      resid: residStr,
      encryptedId: j.data?.encryptedId,
      at: Date.now(),
    };
    saveState(state);
    uploaded++;
    console.log('OK', ref, '->', id, 'objectId', j.objectId);
  }
  console.log(`上传 ${uploaded} / 跳过 ${skipped} / 缺失 ${missing}`);
}

main().catch((e) => {
  console.error(e.message || e);
  process.exit(1);
});
