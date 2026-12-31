//! 后量子端到端信封。
//!
//! 组合（不自创密码学）：
//! - 密钥交换：`X25519`（临时密钥）**混合** `ML-KEM-768`（FIPS 203）；
//! - 派生：`HKDF-SHA256`；
//! - 加密：`XChaCha20-Poly1305`（24 字节随机 nonce，AAD 绑定上下文）；
//! - 签名：`Ed25519`（设备身份；后续可加 ML-DSA 双签）。
//!
//! 这是软件层面能做到的「抗量子」：QKD 需要量子硬件，不在本模块范围。
//!
//! 只用于两条我们自己能控制格式的通道：
//! 1. 智慧树自建群（`@TGS#…`）；
//! 2. 广软内部邮件（postmaster 除外）。
//! 其余渠道保持明文，避免官方前端读不了。
//!
//! 信封格式：
//! `RU41ENC1:` + base64url(JSON)：
//! `{v, alg, kid, eph, kem, nonce, ct, spk, sig}`

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use ml_kem::kem::{Decapsulate, Encapsulate};
use ml_kem::kem::{DecapsulationKey, EncapsulationKey};
use ml_kem::{EncodedSizeUser, KemCore, MlKem768, MlKem768Params};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

/// 信封前缀；用于「这是不是一条加密消息」的快速判断。
///
/// 故意**不带产品名**：开源项目的前缀会被平台/爬虫当指纹识别，
/// 但安全性不依赖它（Kerckhoffs：算法公开、密钥保密）。
/// 旧消息仍是 `RU41ENC1:`，读取同时兼容。
pub const PREFIX: &str = "E2EE1:";
/// 兼容旧前缀（2026-12-31 之前写入的消息）。
pub const LEGACY_PREFIX: &str = "RU41ENC1:";
const ALG: &str = "x25519+mlkem768/xchacha20poly1305+ed25519";
const HKDF_INFO: &[u8] = b"ru41-pqc-v1";

/// 本机设备身份（全部私钥只存本地 0600 文件）。
pub struct Identity {
    x_sk: StaticSecret,
    mlkem_dk: DecapsulationKey<MlKem768Params>,
    sign_sk: SigningKey,
    kid: String,
    path: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    v: u32,
    kid: String,
    x_sk: String,
    mlkem_dk: String,
    sign_sk: String,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    v: u32,
    alg: String,
    kid: String,
    eph: String,
    kem: String,
    nonce: String,
    ct: String,
    spk: String,
    sig: String,
}

impl Identity {
    /// 加载或创建身份；`path` 是身份文件路径。
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if path.exists() {
            return Self::load(&path);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建密钥目录失败: {}", parent.display()))?;
        }
        let identity = Self::generate(path.clone())?;
        identity.save()?;
        Ok(identity)
    }

    /// 默认身份路径：`$RU41_CRYPTO_IDENTITY` → `$RU41_HOME/data/pqc/identity.json`
    /// → `/data/pqc/identity.json` → 当前目录 `.ru41/pqc/identity.json`。
    pub fn default_path() -> PathBuf {
        if let Ok(path) = std::env::var("RU41_CRYPTO_IDENTITY")
            && !path.trim().is_empty()
        {
            return PathBuf::from(path);
        }
        if let Ok(root) = std::env::var("RU41_HOME")
            && !root.trim().is_empty()
        {
            return PathBuf::from(root).join("data/pqc/identity.json");
        }
        if Path::new("/data").is_dir() {
            return PathBuf::from("/data/pqc/identity.json");
        }
        PathBuf::from(".ru41/pqc/identity.json")
    }

    pub fn load_or_create_default() -> Result<Self> {
        Self::load_or_create(Self::default_path())
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn generate(path: PathBuf) -> Result<Self> {
        let mut rng = OsRng;
        let x_sk = StaticSecret::random_from_rng(OsRng);
        let (mlkem_dk, mlkem_ek) = MlKem768::generate(&mut rng);
        let sign_sk = SigningKey::generate(&mut rng);
        let mut hasher = Sha256::new();
        hasher.update(mlkem_ek.as_bytes());
        hasher.update(PublicKey::from(&x_sk).as_bytes());
        let digest = hasher.finalize();
        let kid = digest[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        Ok(Self {
            x_sk,
            mlkem_dk,
            sign_sk,
            kid,
            path,
        })
    }

    fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("读取密钥文件失败: {}", path.display()))?;
        let stored: Stored = serde_json::from_str(&raw).context("解析密钥文件失败")?;
        ensure!(stored.v == 1, "不支持的密钥版本: {}", stored.v);
        let x_bytes = URL_SAFE_NO_PAD.decode(&stored.x_sk)?;
        let x_arr: [u8; 32] = x_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("x25519 私钥长度不是 32"))?;
        let dk_bytes = URL_SAFE_NO_PAD.decode(&stored.mlkem_dk)?;
        let dk_enc: ml_kem::Encoded<DecapsulationKey<MlKem768Params>> = dk_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("ML-KEM 私钥长度不匹配"))?;
        let sign_bytes = URL_SAFE_NO_PAD.decode(&stored.sign_sk)?;
        let sign_arr: [u8; 32] = sign_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("Ed25519 私钥长度不是 32"))?;
        Ok(Self {
            x_sk: StaticSecret::from(x_arr),
            mlkem_dk: DecapsulationKey::<MlKem768Params>::from_bytes(&dk_enc),
            sign_sk: SigningKey::from_bytes(&sign_arr),
            kid: stored.kid,
            path: path.to_path_buf(),
        })
    }

    fn save(&self) -> Result<()> {
        let mlkem_ek = self.mlkem_dk.encapsulation_key();
        let stored = Stored {
            v: 1,
            kid: self.kid.clone(),
            x_sk: URL_SAFE_NO_PAD.encode(self.x_sk.to_bytes()),
            mlkem_dk: URL_SAFE_NO_PAD.encode(self.mlkem_dk.as_bytes()),
            sign_sk: URL_SAFE_NO_PAD.encode(self.sign_sk.to_bytes()),
        };
        let body = serde_json::to_string_pretty(&stored)?;
        fs::write(&self.path, body)
            .with_context(|| format!("写入密钥文件失败: {}", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
        }
        let _ = mlkem_ek;
        Ok(())
    }

    /// 加密到「本设备」公钥（自聊/自建群/内部邮件都是自己读）。
    pub fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<String> {
        let mut rng = OsRng;
        let eph = StaticSecret::random_from_rng(OsRng);
        let eph_pk = PublicKey::from(&eph);
        let ek = self.mlkem_dk.encapsulation_key();
        let (kem_ct, kem_ss) = ek
            .encapsulate(&mut rng)
            .map_err(|_| anyhow!("ML-KEM 封装失败"))?;
        let x_ss = eph.diffie_hellman(&PublicKey::from(&self.x_sk));
        let key = derive_key(x_ss.as_bytes(), kem_ss.as_slice(), HKDF_INFO)?;

        let mut nonce = [0u8; 24];
        rng.fill_bytes(&mut nonce);
        let cipher = XChaCha20Poly1305::new((&key).into());
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| anyhow!("加密失败"))?;

        let mut envelope = Envelope {
            v: 1,
            alg: ALG.to_owned(),
            kid: self.kid.clone(),
            eph: URL_SAFE_NO_PAD.encode(eph_pk.as_bytes()),
            kem: URL_SAFE_NO_PAD.encode(kem_ct.as_slice()),
            nonce: URL_SAFE_NO_PAD.encode(nonce),
            ct: URL_SAFE_NO_PAD.encode(&ct),
            spk: URL_SAFE_NO_PAD.encode(self.sign_sk.verifying_key().as_bytes()),
            sig: String::new(),
        };
        let signed = signing_bytes(&envelope)?;
        envelope.sig = URL_SAFE_NO_PAD.encode(self.sign_sk.sign(&signed).to_bytes());
        Ok(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&envelope)?)
        ))
    }

    /// 打开本设备加密的信封；签名/AAD 不匹配都算失败。
    pub fn open(&self, envelope: &str, aad: &[u8]) -> Result<Vec<u8>> {
        let body = envelope
            .trim()
            .strip_prefix(PREFIX)
            .or_else(|| envelope.trim().strip_prefix(LEGACY_PREFIX))
            .ok_or_else(|| anyhow!("不是端到端加密信封"))?;
        let raw = URL_SAFE_NO_PAD.decode(body)?;
        if let Ok(env2) = serde_json::from_slice::<Envelope2>(&raw)
            && env2.v == 2
        {
            return self.open_multi(&env2, aad);
        }
        let env: Envelope = serde_json::from_slice(&raw)?;
        ensure!(env.v == 1, "不支持的信封版本: {}", env.v);
        ensure!(env.alg == ALG, "不支持的算法: {}", env.alg);
        ensure!(env.kid == self.kid, "信封不是发给本设备的（kid 不匹配）");

        let spk: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&env.spk)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("发送方公钥长度错误"))?;
        let verifying = VerifyingKey::from_bytes(&spk)?;
        let sig_bytes: [u8; 64] = URL_SAFE_NO_PAD
            .decode(&env.sig)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("签名长度错误"))?;
        let signed = signing_bytes(&env)?;
        verifying
            .verify_strict(&signed, &Signature::from_bytes(&sig_bytes))
            .map_err(|_| anyhow!("信封签名校验失败"))?;

        let eph: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&env.eph)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("临时公钥长度错误"))?;
        let kem_ct: ml_kem::Ciphertext<MlKem768> = URL_SAFE_NO_PAD
            .decode(&env.kem)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("ML-KEM 密文长度错误"))?;
        let kem_ss = self
            .mlkem_dk
            .decapsulate(&kem_ct)
            .map_err(|_| anyhow!("ML-KEM 解封装失败"))?;
        let x_ss = self.x_sk.diffie_hellman(&PublicKey::from(eph));
        let key = derive_key(x_ss.as_bytes(), kem_ss.as_slice(), HKDF_INFO)?;
        let nonce: [u8; 24] = URL_SAFE_NO_PAD
            .decode(&env.nonce)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("nonce 长度错误"))?;
        let cipher = XChaCha20Poly1305::new((&key).into());
        cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &URL_SAFE_NO_PAD.decode(&env.ct)?,
                    aad,
                },
            )
            .map_err(|_| anyhow!("解密失败（密钥或 AAD 不匹配）"))
    }

    /// 是否是本模块生成的信封（新旧前缀都算）。
    pub fn is_envelope(text: &str) -> bool {
        let text = text.trim_start();
        text.starts_with(PREFIX) || text.starts_with(LEGACY_PREFIX)
    }
}

fn derive_key(x_ss: &[u8; 32], kem_ss: &[u8], info: &[u8]) -> Result<[u8; 32]> {
    let mut ikm = Vec::with_capacity(64);
    ikm.extend_from_slice(x_ss);
    ikm.extend_from_slice(kem_ss);
    let hk = Hkdf::<Sha256>::new(None, &ikm);
    let mut key = [0u8; 32];
    hk.expand(info, &mut key)
        .map_err(|_| anyhow!("HKDF 派生失败"))?;
    Ok(key)
}

/// 签名覆盖的规范化字节：`v|alg|kid|eph|kem|nonce|ct`（不含 sig 本身）。
fn signing_bytes(env: &Envelope) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for part in [
        env.v.to_string().as_str(),
        &env.alg,
        &env.kid,
        &env.eph,
        &env.kem,
        &env.nonce,
        &env.ct,
    ] {
        out.extend_from_slice(part.as_bytes());
        out.push(b'|');
    }
    Ok(out)
}

/// 编译期保证没有把私钥意外 Debug 出去。
impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("kid", &self.kid)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// 可公开分发的设备公钥（邮件头 / 配对二维码里传的就是它）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicIdentity {
    pub kid: String,
    /// base64url(X25519 公钥)
    pub x: String,
    /// base64url(ML-KEM-768 封装公钥)
    pub kem: String,
    /// base64url(Ed25519 验签公钥)
    pub spk: String,
}

impl PublicIdentity {
    /// 压成一行 base64url(JSON)，放进 `X-Ru41-Pubkey` 邮件头。
    pub fn to_header(&self) -> Result<String> {
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?))
    }

    pub fn from_header(value: &str) -> Result<Self> {
        let raw = URL_SAFE_NO_PAD
            .decode(value.trim())
            .context("公钥头不是 base64url")?;
        let key: Self = serde_json::from_slice(&raw).context("公钥头 JSON 解析失败")?;
        ensure!(!key.kid.is_empty(), "公钥头缺少 kid");
        Ok(key)
    }

    fn x_bytes(&self) -> Result<[u8; 32]> {
        URL_SAFE_NO_PAD
            .decode(&self.x)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("X25519 公钥长度错误"))
    }

    fn kem_key(&self) -> Result<EncapsulationKey<MlKem768Params>> {
        let bytes = URL_SAFE_NO_PAD.decode(&self.kem)?;
        let enc = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("ML-KEM 公钥长度错误"))?;
        Ok(EncapsulationKey::<MlKem768Params>::from_bytes(&enc))
    }
}

#[derive(Serialize, Deserialize)]
struct Wrap {
    kid: String,
    eph: String,
    kem: String,
    nonce: String,
    ct: String,
}

#[derive(Serialize, Deserialize)]
struct Envelope2 {
    v: u32,
    alg: String,
    sender: String,
    wraps: Vec<Wrap>,
    nonce: String,
    ct: String,
    sig: String,
}

impl Identity {
    /// 导出可公开分发的公钥。
    pub fn public(&self) -> PublicIdentity {
        let ek = self.mlkem_dk.encapsulation_key();
        PublicIdentity {
            kid: self.kid.clone(),
            x: URL_SAFE_NO_PAD.encode(PublicKey::from(&self.x_sk).as_bytes()),
            kem: URL_SAFE_NO_PAD.encode(ek.as_bytes()),
            spk: URL_SAFE_NO_PAD.encode(self.sign_sk.verifying_key().as_bytes()),
        }
    }

    /// 一封信封给多个收件人：内容密钥随机生成，每个收件人各封装一次。
    pub fn seal_multi(
        &self,
        plaintext: &[u8],
        aad: &[u8],
        recipients: &[PublicIdentity],
    ) -> Result<String> {
        ensure!(!recipients.is_empty(), "至少需要一个收件人公钥");
        let mut rng = OsRng;
        let mut content_key = [0u8; 32];
        rng.fill_bytes(&mut content_key);

        let mut wraps = Vec::with_capacity(recipients.len());
        for recipient in recipients {
            let eph = StaticSecret::random_from_rng(OsRng);
            let ek = recipient.kem_key()?;
            let (kem_ct, kem_ss) = ek
                .encapsulate(&mut rng)
                .map_err(|_| anyhow!("ML-KEM 封装失败"))?;
            let x_ss = eph.diffie_hellman(&PublicKey::from(recipient.x_bytes()?));
            let kek = derive_key(x_ss.as_bytes(), kem_ss.as_slice(), b"ru41-pqc-wrap-v1")?;
            let mut nonce = [0u8; 24];
            rng.fill_bytes(&mut nonce);
            let cipher = XChaCha20Poly1305::new((&kek).into());
            let mut wrap_aad = Vec::from(aad);
            wrap_aad.extend_from_slice(recipient.kid.as_bytes());
            let ct = cipher
                .encrypt(
                    XNonce::from_slice(&nonce),
                    Payload {
                        msg: &content_key,
                        aad: &wrap_aad,
                    },
                )
                .map_err(|_| anyhow!("封装内容密钥失败"))?;
            wraps.push(Wrap {
                kid: recipient.kid.clone(),
                eph: URL_SAFE_NO_PAD.encode(PublicKey::from(&eph).as_bytes()),
                kem: URL_SAFE_NO_PAD.encode(kem_ct.as_slice()),
                nonce: URL_SAFE_NO_PAD.encode(nonce),
                ct: URL_SAFE_NO_PAD.encode(ct),
            });
        }

        let mut nonce = [0u8; 24];
        rng.fill_bytes(&mut nonce);
        let cipher = XChaCha20Poly1305::new((&content_key).into());
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| anyhow!("加密正文失败"))?;

        let mut envelope = Envelope2 {
            v: 2,
            alg: ALG.to_owned(),
            sender: URL_SAFE_NO_PAD.encode(self.sign_sk.verifying_key().as_bytes()),
            wraps,
            nonce: URL_SAFE_NO_PAD.encode(nonce),
            ct: URL_SAFE_NO_PAD.encode(&ct),
            sig: String::new(),
        };
        envelope.sig =
            URL_SAFE_NO_PAD.encode(self.sign_sk.sign(&signing_bytes2(&envelope)?).to_bytes());
        Ok(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&envelope)?)
        ))
    }
}

impl Identity {
    fn open_multi(&self, env: &Envelope2, aad: &[u8]) -> Result<Vec<u8>> {
        ensure!(env.alg == ALG, "不支持的算法: {}", env.alg);
        let spk: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&env.sender)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("发送方公钥长度错误"))?;
        let verifying = VerifyingKey::from_bytes(&spk)?;
        let sig: [u8; 64] = URL_SAFE_NO_PAD
            .decode(&env.sig)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("签名长度错误"))?;
        verifying
            .verify_strict(&signing_bytes2(env)?, &Signature::from_bytes(&sig))
            .map_err(|_| anyhow!("信封签名校验失败"))?;

        let wrap = env
            .wraps
            .iter()
            .find(|wrap| wrap.kid == self.kid)
            .ok_or_else(|| anyhow!("信封没有给本设备的密钥封装（kid 不匹配）"))?;
        let eph: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&wrap.eph)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("临时公钥长度错误"))?;
        let kem_ct: ml_kem::Ciphertext<MlKem768> = URL_SAFE_NO_PAD
            .decode(&wrap.kem)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("ML-KEM 密文长度错误"))?;
        let kem_ss = self
            .mlkem_dk
            .decapsulate(&kem_ct)
            .map_err(|_| anyhow!("ML-KEM 解封装失败"))?;
        let x_ss = self.x_sk.diffie_hellman(&PublicKey::from(eph));
        let kek = derive_key(x_ss.as_bytes(), kem_ss.as_slice(), b"ru41-pqc-wrap-v1")?;
        let mut wrap_aad = Vec::from(aad);
        wrap_aad.extend_from_slice(wrap.kid.as_bytes());
        let nonce: [u8; 24] = URL_SAFE_NO_PAD
            .decode(&wrap.nonce)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("nonce 长度错误"))?;
        let cipher = XChaCha20Poly1305::new((&kek).into());
        let content_key = cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &URL_SAFE_NO_PAD.decode(&wrap.ct)?,
                    aad: &wrap_aad,
                },
            )
            .map_err(|_| anyhow!("解封装内容密钥失败"))?;
        let key: [u8; 32] = content_key
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("内容密钥长度错误"))?;
        let nonce: [u8; 24] = URL_SAFE_NO_PAD
            .decode(&env.nonce)?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("nonce 长度错误"))?;
        let cipher = XChaCha20Poly1305::new((&key).into());
        cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &URL_SAFE_NO_PAD.decode(&env.ct)?,
                    aad,
                },
            )
            .map_err(|_| anyhow!("解密正文失败"))
    }
}

fn signing_bytes2(env: &Envelope2) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(env.v.to_string().as_bytes());
    out.push(b'|');
    out.extend_from_slice(env.alg.as_bytes());
    out.push(b'|');
    out.extend_from_slice(env.sender.as_bytes());
    out.push(b'|');
    for wrap in &env.wraps {
        for part in [&wrap.kid, &wrap.eph, &wrap.kem, &wrap.nonce, &wrap.ct] {
            out.extend_from_slice(part.as_bytes());
            out.push(b'|');
        }
    }
    out.extend_from_slice(env.nonce.as_bytes());
    out.push(b'|');
    out.extend_from_slice(env.ct.as_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> (tempfile::TempDir, Identity) {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(dir.path().join("identity.json")).unwrap();
        (dir, id)
    }

    #[test]
    fn round_trip() {
        let (_dir, id) = identity();
        let sealed = id.seal("你好，世界".as_bytes(), b"zhs:@TGS#1").unwrap();
        assert!(Identity::is_envelope(&sealed));
        let opened = id.open(&sealed, b"zhs:@TGS#1").unwrap();
        assert_eq!(opened, "你好，世界".as_bytes());
    }

    #[test]
    fn aad_mismatch_fails() {
        let (_dir, id) = identity();
        let sealed = id.seal(b"x", b"mail:internal").unwrap();
        assert!(id.open(&sealed, b"mail:other").is_err());
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let (_dir, id) = identity();
        let sealed = id.seal(b"hello", b"ctx").unwrap();
        let mut chars: Vec<char> = sealed.chars().collect();
        let idx = chars.len() - 5;
        chars[idx] = if chars[idx] == 'A' { 'B' } else { 'A' };
        let broken: String = chars.into_iter().collect();
        assert!(id.open(&broken, b"ctx").is_err());
    }

    #[test]
    fn other_device_cannot_open() {
        let (_a, alice) = identity();
        let (_b, bob) = identity();
        let sealed = alice.seal(b"secret", b"ctx").unwrap();
        assert!(bob.open(&sealed, b"ctx").is_err());
    }

    #[test]
    fn identity_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.json");
        let first = Identity::load_or_create(&path).unwrap();
        let second = Identity::load_or_create(&path).unwrap();
        assert_eq!(first.kid(), second.kid());
        let sealed = first.seal(b"x", b"ctx").unwrap();
        assert_eq!(second.open(&sealed, b"ctx").unwrap(), b"x");
    }

    #[test]
    fn legacy_prefix_still_opens() {
        let (_dir, id) = identity();
        let sealed = id.seal(b"old", b"ctx").unwrap();
        assert!(sealed.starts_with(PREFIX));
        let legacy = format!("RU41ENC1:{}", &sealed[PREFIX.len()..]);
        assert!(Identity::is_envelope(&legacy));
        assert_eq!(id.open(&legacy, b"ctx").unwrap(), b"old");
    }

    #[test]
    fn multi_recipients_each_can_open() {
        let (_a, alice) = identity();
        let (_b, bob) = identity();
        let (_c, carol) = identity();
        let recipients = vec![alice.public(), bob.public()];
        let sealed = alice
            .seal_multi(b"hello both", b"mail:bob@gzus.edu.cn", &recipients)
            .unwrap();
        assert!(Identity::is_envelope(&sealed));
        assert_eq!(
            alice.open(&sealed, b"mail:bob@gzus.edu.cn").unwrap(),
            b"hello both"
        );
        assert_eq!(
            bob.open(&sealed, b"mail:bob@gzus.edu.cn").unwrap(),
            b"hello both"
        );
        assert!(carol.open(&sealed, b"mail:bob@gzus.edu.cn").is_err());
        assert!(bob.open(&sealed, b"mail:other").is_err());
    }

    #[test]
    fn public_identity_header_roundtrip() {
        let (_dir, id) = identity();
        let header = id.public().to_header().unwrap();
        let parsed = PublicIdentity::from_header(&header).unwrap();
        assert_eq!(parsed, id.public());
    }

    #[test]
    fn plaintext_is_not_an_envelope() {
        assert!(!Identity::is_envelope("普通消息"));
        assert!(Identity::is_envelope("RU41ENC1:abc"));
    }
}
