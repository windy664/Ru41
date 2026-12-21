// 学习通笔记客户端加密：本地 AES-256-GCM，平台只看到密文。
//
// 威胁模型：平台（超星/学校）不可信——笔记正文会被内容审查（笔记对象里有
// hasSensitive 字段），也可能被用于模型训练。这里只保护**正文**；标题、
// 文件夹名、时间戳仍是明文元数据（需要时可用 --opaque 把标题换成哈希）。
//
// 密钥：$CXNOTES_KEY_FILE（默认 ~/.config/ru41/chaoxing-notes.key），
// 文件内容是 base64 的 32 字节随机密钥，权限 0600；不存在时自动生成。
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import crypto from 'node:crypto';

const MAGIC = 'RU41ENC1:';
const MAGIC_MOJI = '锟斤'; // 真·乱码模式：密文按 GBK 双字节字符编码（看起来像「浣犲ソ/鏁板」）

let gbkTable = null;
function gbk() {
  if (gbkTable) return gbkTable;
  const dec = new TextDecoder('gbk');
  const arr = [];
  const map = new Map();
  for (let lead = 0x81; lead <= 0xfe; lead++) {
    for (let trail = 0x40; trail <= 0xfe; trail++) {
      if (trail === 0x7f) continue;
      const ch = dec.decode(Uint8Array.from([lead, trail]));
      if (ch && ch.length === 1 && ch !== '\uFFFD' && !map.has(ch)) {
        map.set(ch, arr.length);
        arr.push(ch);
      }
    }
  }
  gbkTable = { arr, map };
  return gbkTable;
}

/** 3 字节 → 2 个 GBK 字符；用 0 补齐，前缀「锟斤」+补位数字。 */
function encodeMojibake(buf) {
  const { arr } = gbk();
  const N = arr.length;
  const pad = (3 - (buf.length % 3)) % 3;
  const b = Buffer.concat([buf, Buffer.alloc(pad)]);
  let s = MAGIC_MOJI + String(pad);
  for (let i = 0; i < b.length; i += 3) {
    const v = b[i] * 65536 + b[i + 1] * 256 + b[i + 2];
    s += arr[v % N] + arr[Math.floor(v / N)];
  }
  return s;
}

function decodeMojibake(str) {
  const { arr, map } = gbk();
  const N = arr.length;
  const s = str.replace(/\s+/g, '');
  if (!s.startsWith(MAGIC_MOJI)) throw new Error('不是合法的乱码密文');
  const pad = Number(s[2]);
  const body = s.slice(3);
  const out = [];
  for (let i = 0; i < body.length; i += 2) {
    const a = map.get(body[i]);
    const c = map.get(body[i + 1]);
    if (a === undefined || c === undefined) throw new Error('乱码密文里有未知字符');
    const v = a + c * N;
    out.push((v >> 16) & 255, (v >> 8) & 255, v & 255);
  }
  let buf = Buffer.from(out);
  if (pad) buf = buf.subarray(0, buf.length - pad);
  return buf;
}

export function keyFile() {
  return process.env.CXNOTES_KEY_FILE || path.join(os.homedir(), '.config/ru41/chaoxing-notes.key');
}

export function loadKey({ create = true } = {}) {
  const file = keyFile();
  try {
    const raw = Buffer.from(fs.readFileSync(file, 'utf8').trim(), 'base64');
    if (raw.length !== 32) throw new Error('密钥长度不对: ' + raw.length);
    return raw;
  } catch (e) {
    if (!create) throw e;
    const key = crypto.randomBytes(32);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, key.toString('base64') + '\n', { mode: 0o600 });
    return key;
  }
}

export function encryptText(plain, key = loadKey(), { cjk = false } = {}) {
  const nonce = crypto.randomBytes(12);
  const cipher = crypto.createCipheriv('aes-256-gcm', key, nonce);
  const ct = Buffer.concat([cipher.update(plain, 'utf8'), cipher.final()]);
  const tag = cipher.getAuthTag();
  const payload = Buffer.concat([nonce, tag, ct]);
  if (cjk) return encodeMojibake(payload);
  // 每 1000 字符换行：避免把 90KB 的 base64 塞成单个段落，编辑器 ydoc 同步会卡死。
  const b64 = payload.toString('base64url').replace(/(.{1000})/g, '$1\n');
  return MAGIC + b64;
}

export function decryptText(blob, key = loadKey()) {
  const s = String(blob);
  let buf;
  if (s.replace(/\s+/g, '').startsWith(MAGIC_MOJI)) {
    buf = decodeMojibake(s);
  } else {
    const flat = s.replace(/\s+/g, '');
    if (!flat.startsWith(MAGIC)) throw new Error('不是 ru41 加密笔记');
    buf = Buffer.from(flat.slice(MAGIC.length), 'base64url');
  }
  const nonce = buf.subarray(0, 12);
  const tag = buf.subarray(12, 28);
  const ct = buf.subarray(28);
  const d = crypto.createDecipheriv('aes-256-gcm', key, nonce);
  d.setAuthTag(tag);
  return Buffer.concat([d.update(ct), d.final()]).toString('utf8');
}

export function isEncrypted(blob) {
  const flat = String(blob).replace(/\s+/g, '');
  return flat.startsWith(MAGIC) || flat.startsWith(MAGIC_MOJI);
}

/** 标题脱敏：HMAC(key, 明文标题) 前 16 个 hex，稳定且不泄露标题。 */
export function opaqueTitle(title, key = loadKey()) {
  return 'n-' + crypto.createHmac('sha256', key).update(title).digest('hex').slice(0, 16);
}
