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

export function encryptText(plain, key = loadKey()) {
  const nonce = crypto.randomBytes(12);
  const cipher = crypto.createCipheriv('aes-256-gcm', key, nonce);
  const ct = Buffer.concat([cipher.update(plain, 'utf8'), cipher.final()]);
  const tag = cipher.getAuthTag();
  // 每 1000 字符换行：避免把 90KB 的 base64 塞成单个段落，编辑器 ydoc 同步会卡死。
  const b64 = Buffer.concat([nonce, tag, ct]).toString('base64url').replace(/(.{1000})/g, '$1\n');
  return MAGIC + b64;
}

export function decryptText(blob, key = loadKey()) {
  const s = String(blob).replace(/\s+/g, '');
  if (!s.startsWith(MAGIC)) throw new Error('不是 ru41 加密笔记');
  const buf = Buffer.from(s.slice(MAGIC.length), 'base64url');
  const nonce = buf.subarray(0, 12);
  const tag = buf.subarray(12, 28);
  const ct = buf.subarray(28);
  const d = crypto.createDecipheriv('aes-256-gcm', key, nonce);
  d.setAuthTag(tag);
  return Buffer.concat([d.update(ct), d.final()]).toString('utf8');
}

export function isEncrypted(blob) {
  return String(blob).replace(/\s+/g, '').startsWith(MAGIC);
}

/** 标题脱敏：HMAC(key, 明文标题) 前 16 个 hex，稳定且不泄露标题。 */
export function opaqueTitle(title, key = loadKey()) {
  return 'n-' + crypto.createHmac('sha256', key).update(title).digest('hex').slice(0, 16);
}
