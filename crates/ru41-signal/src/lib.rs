//! Ru41 的 Signal 1:1 会话封装（PQXDH + 文件持久化）。
//!
//! 依赖 `libsignal-protocol`（AGPL-3.0-only）：目前唯一大规模上线的
//! 「1:1 + 后量子」实现。
//!
//! 这个 crate 只负责：
//! 1. 设备身份 / 预密钥的生成与落盘（libsignal 自带的是纯内存实现）；
//! 2. `PreKeyBundle` 的线格式（JSON + base64），方便经邮件头/IM 传；
//! 3. 建立会话、加密、解密。
//!
//! 传输层不在这里。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use libsignal_protocol::*;
use rand::Rng;
use serde::{Deserialize, Serialize};

const DEVICE: u8 = 1;

type SigResult<T> = std::result::Result<T, SignalProtocolError>;

fn sig_err(error: anyhow::Error) -> SignalProtocolError {
    SignalProtocolError::InvalidArgument(format!("{error:#}"))
}

fn address_key(address: &ProtocolAddress) -> String {
    let name: String = address
        .name()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{name}-{}", u32::from(address.device_id()))
}

fn unix_ms() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64)
}

// ───────────────────────── 身份 ─────────────────────────

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    registration_id: u32,
    private_key: String,
    public_key: String,
}

pub struct IdentityStore {
    root: PathBuf,
    identity: IdentityKeyPair,
    registration_id: u32,
    known: HashMap<String, IdentityKey>,
}

impl IdentityStore {
    fn open(root: &Path) -> Result<Self> {
        let path = root.join("identity.json");
        let (identity, registration_id) = if path.exists() {
            let file: IdentityFile = serde_json::from_str(&fs::read_to_string(&path)?)?;
            (
                IdentityKeyPair::new(
                    IdentityKey::decode(&B64.decode(&file.public_key)?)?,
                    PrivateKey::deserialize(&B64.decode(&file.private_key)?)?,
                ),
                file.registration_id,
            )
        } else {
            let mut rng = rand::rng();
            let pair = IdentityKeyPair::generate(&mut rng);
            let registration_id = rng.random_range(1u32..16380u32);
            let file = IdentityFile {
                registration_id,
                private_key: B64.encode(pair.private_key().serialize()),
                public_key: B64.encode(pair.public_key().serialize()),
            };
            fs::write(&path, serde_json::to_vec_pretty(&file)?)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
            (pair, registration_id)
        };
        let known = load_identities(root)?;
        Ok(Self {
            root: root.to_path_buf(),
            identity,
            registration_id,
            known,
        })
    }

    pub fn identity_key(&self) -> IdentityKey {
        *self.identity.identity_key()
    }
}

#[async_trait(?Send)]
impl IdentityKeyStore for IdentityStore {
    async fn get_identity_key_pair(&self) -> SigResult<IdentityKeyPair> {
        Ok(self.identity)
    }

    async fn get_local_registration_id(&self) -> SigResult<u32> {
        Ok(self.registration_id)
    }

    async fn save_identity(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> SigResult<IdentityChange> {
        let key = address_key(address);
        let change = match self.known.get(&key) {
            Some(existing) if existing == identity => IdentityChange::NewOrUnchanged,
            Some(_) => IdentityChange::ReplacedExisting,
            None => IdentityChange::NewOrUnchanged,
        };
        self.known.insert(key, *identity);
        save_identities(&self.root, &self.known).map_err(sig_err)?;
        Ok(change)
    }

    async fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
        _direction: Direction,
    ) -> SigResult<bool> {
        Ok(self
            .known
            .get(&address_key(address))
            .is_none_or(|known| known == identity))
    }

    async fn get_identity(&self, address: &ProtocolAddress) -> SigResult<Option<IdentityKey>> {
        Ok(self.known.get(&address_key(address)).copied())
    }
}

fn save_identities(root: &Path, known: &HashMap<String, IdentityKey>) -> Result<()> {
    let map: HashMap<&String, String> = known
        .iter()
        .map(|(k, v)| (k, B64.encode(v.serialize())))
        .collect();
    fs::write(
        root.join("identities.json"),
        serde_json::to_vec_pretty(&map)?,
    )?;
    Ok(())
}

fn load_identities(root: &Path) -> Result<HashMap<String, IdentityKey>> {
    let path = root.join("identities.json");
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let map: HashMap<String, String> = serde_json::from_str(&fs::read_to_string(&path)?)?;
    let mut out = HashMap::new();
    for (key, value) in map {
        out.insert(key, IdentityKey::decode(&B64.decode(value)?)?);
    }
    Ok(out)
}

// ───────────────────────── 会话 ─────────────────────────

pub struct SessionStoreImpl {
    root: PathBuf,
    records: HashMap<String, SessionRecord>,
}

impl SessionStoreImpl {
    fn open(root: &Path) -> Result<Self> {
        let mut records = HashMap::new();
        for entry in fs::read_dir(root.join("sessions"))? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("bin") {
                continue;
            }
            let Some(key) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            records.insert(
                key.to_owned(),
                SessionRecord::deserialize(&fs::read(&path)?)?,
            );
        }
        Ok(Self {
            root: root.to_path_buf(),
            records,
        })
    }

    fn flush(&self, key: &str, record: &SessionRecord) -> Result<()> {
        fs::write(
            self.root.join("sessions").join(format!("{key}.bin")),
            record.serialize()?,
        )?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl SessionStore for SessionStoreImpl {
    async fn load_session(&self, address: &ProtocolAddress) -> SigResult<Option<SessionRecord>> {
        Ok(self.records.get(&address_key(address)).cloned())
    }

    async fn store_session(
        &mut self,
        address: &ProtocolAddress,
        record: &SessionRecord,
    ) -> SigResult<()> {
        let key = address_key(address);
        self.flush(&key, record).map_err(sig_err)?;
        self.records.insert(key, record.clone());
        Ok(())
    }
}

// ───────────────────────── 预密钥 ─────────────────────────

pub struct PreKeyStoreImpl {
    root: PathBuf,
    records: HashMap<u32, PreKeyRecord>,
}

impl PreKeyStoreImpl {
    fn open(root: &Path) -> Result<Self> {
        let mut records = HashMap::new();
        for entry in fs::read_dir(root.join("prekeys"))? {
            let path = entry?.path();
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            records.insert(id, PreKeyRecord::deserialize(&fs::read(&path)?)?);
        }
        Ok(Self {
            root: root.to_path_buf(),
            records,
        })
    }

    fn put(&mut self, id: u32, record: &PreKeyRecord) -> Result<()> {
        fs::write(
            self.root.join("prekeys").join(format!("{id}.bin")),
            record.serialize()?,
        )?;
        self.records.insert(id, record.clone());
        Ok(())
    }
}

#[async_trait(?Send)]
impl PreKeyStore for PreKeyStoreImpl {
    async fn get_pre_key(&self, id: PreKeyId) -> SigResult<PreKeyRecord> {
        self.records
            .get(&u32::from(id))
            .cloned()
            .ok_or(SignalProtocolError::InvalidPreKeyId)
    }

    async fn save_pre_key(&mut self, id: PreKeyId, record: &PreKeyRecord) -> SigResult<()> {
        self.put(u32::from(id), record).map_err(sig_err)
    }

    async fn remove_pre_key(&mut self, id: PreKeyId) -> SigResult<()> {
        let n = u32::from(id);
        let _ = fs::remove_file(self.root.join("prekeys").join(format!("{n}.bin")));
        self.records.remove(&n);
        Ok(())
    }
}

pub struct SignedStoreImpl {
    root: PathBuf,
    records: HashMap<u32, SignedPreKeyRecord>,
}

impl SignedStoreImpl {
    fn open(root: &Path) -> Result<Self> {
        let mut records = HashMap::new();
        for entry in fs::read_dir(root.join("signed"))? {
            let path = entry?.path();
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            records.insert(id, SignedPreKeyRecord::deserialize(&fs::read(&path)?)?);
        }
        Ok(Self {
            root: root.to_path_buf(),
            records,
        })
    }

    fn put(&mut self, id: u32, record: &SignedPreKeyRecord) -> Result<()> {
        fs::write(
            self.root.join("signed").join(format!("{id}.bin")),
            record.serialize()?,
        )?;
        self.records.insert(id, record.clone());
        Ok(())
    }
}

#[async_trait(?Send)]
impl SignedPreKeyStore for SignedStoreImpl {
    async fn get_signed_pre_key(&self, id: SignedPreKeyId) -> SigResult<SignedPreKeyRecord> {
        self.records
            .get(&u32::from(id))
            .cloned()
            .ok_or(SignalProtocolError::InvalidSignedPreKeyId)
    }

    async fn save_signed_pre_key(
        &mut self,
        id: SignedPreKeyId,
        record: &SignedPreKeyRecord,
    ) -> SigResult<()> {
        self.put(u32::from(id), record).map_err(sig_err)
    }
}

pub struct KyberStoreImpl {
    root: PathBuf,
    records: HashMap<u32, KyberPreKeyRecord>,
}

impl KyberStoreImpl {
    fn open(root: &Path) -> Result<Self> {
        let mut records = HashMap::new();
        for entry in fs::read_dir(root.join("kyber"))? {
            let path = entry?.path();
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            records.insert(id, KyberPreKeyRecord::deserialize(&fs::read(&path)?)?);
        }
        Ok(Self {
            root: root.to_path_buf(),
            records,
        })
    }

    fn put(&mut self, id: u32, record: &KyberPreKeyRecord) -> Result<()> {
        fs::write(
            self.root.join("kyber").join(format!("{id}.bin")),
            record.serialize()?,
        )?;
        self.records.insert(id, record.clone());
        Ok(())
    }
}

#[async_trait(?Send)]
impl KyberPreKeyStore for KyberStoreImpl {
    async fn get_kyber_pre_key(&self, id: KyberPreKeyId) -> SigResult<KyberPreKeyRecord> {
        self.records
            .get(&u32::from(id))
            .cloned()
            .ok_or(SignalProtocolError::InvalidKyberPreKeyId)
    }

    async fn save_kyber_pre_key(
        &mut self,
        id: KyberPreKeyId,
        record: &KyberPreKeyRecord,
    ) -> SigResult<()> {
        self.put(u32::from(id), record).map_err(sig_err)
    }

    async fn mark_kyber_pre_key_used(
        &mut self,
        _id: KyberPreKeyId,
        _ec: SignedPreKeyId,
        _base: &PublicKey,
    ) -> SigResult<()> {
        Ok(())
    }
}

// ───────────────────────── 设备 ─────────────────────────

/// 一台设备的完整 Signal 状态。
pub struct Device {
    pub identity_store: IdentityStore,
    pub session_store: SessionStoreImpl,
    pub pre_key_store: PreKeyStoreImpl,
    pub signed_pre_key_store: SignedStoreImpl,
    pub kyber_pre_key_store: KyberStoreImpl,
}

impl Device {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        for dir in ["sessions", "prekeys", "signed", "kyber"] {
            fs::create_dir_all(root.join(dir))?;
        }
        Ok(Self {
            identity_store: IdentityStore::open(root)?,
            session_store: SessionStoreImpl::open(root)?,
            pre_key_store: PreKeyStoreImpl::open(root)?,
            signed_pre_key_store: SignedStoreImpl::open(root)?,
            kyber_pre_key_store: KyberStoreImpl::open(root)?,
        })
    }

    pub fn address(name: &str) -> Result<ProtocolAddress> {
        Ok(ProtocolAddress::new(
            name.to_owned(),
            DeviceId::new(DEVICE).map_err(|e| anyhow!("device id: {e}"))?,
        ))
    }

    /// 生成一份新的 `PreKeyBundle`（一次性预密钥 + 签名预密钥 + Kyber 预密钥）。
    pub fn prekey_bundle(&mut self) -> Result<PreKeyBundle> {
        let mut rng = rand::rng();
        let pair = KeyPair::generate(&mut rng);
        let pre_id = rng.random_range(1u32..1_000_000u32);
        self.pre_key_store
            .put(pre_id, &PreKeyRecord::new(pre_id.into(), &pair))?;

        let signed_pair = KeyPair::generate(&mut rng);
        let signed_id = rng.random_range(1u32..1_000_000u32);
        let signed_sig = self
            .identity_store
            .identity
            .private_key()
            .calculate_signature(&signed_pair.public_key.serialize(), &mut rng)?;
        self.signed_pre_key_store.put(
            signed_id,
            &SignedPreKeyRecord::new(
                signed_id.into(),
                Timestamp::from_epoch_millis(unix_ms()?),
                &signed_pair,
                &signed_sig,
            ),
        )?;

        let kyber_pair = kem::KeyPair::generate(kem::KeyType::Kyber1024, &mut rng);
        let kyber_id = rng.random_range(1u32..1_000_000u32);
        let kyber_sig = self
            .identity_store
            .identity
            .private_key()
            .calculate_signature(&kyber_pair.public_key.serialize(), &mut rng)?;
        self.kyber_pre_key_store.put(
            kyber_id,
            &KyberPreKeyRecord::new(
                kyber_id.into(),
                Timestamp::from_epoch_millis(unix_ms()?),
                &kyber_pair,
                &kyber_sig,
            ),
        )?;

        PreKeyBundle::new(
            self.identity_store.registration_id,
            DeviceId::new(DEVICE).map_err(|e| anyhow!("device id: {e}"))?,
            Some((pre_id.into(), pair.public_key)),
            signed_id.into(),
            signed_pair.public_key,
            signed_sig.to_vec(),
            kyber_id.into(),
            kyber_pair.public_key.clone(),
            kyber_sig.to_vec(),
            self.identity_store.identity_key(),
        )
        .map_err(Into::into)
    }

    /// 用对端 bundle 建立会话。
    pub fn process_bundle(
        &mut self,
        remote: &ProtocolAddress,
        bundle: &PreKeyBundle,
    ) -> Result<()> {
        let mut rng = rand::rng();
        let local = Self::address(remote.name())?;
        block(initiate_session(
            remote,
            &local,
            &mut self.session_store,
            &mut self.identity_store,
            bundle,
            std::time::SystemTime::now(),
            &mut rng,
        ))?;
        Ok(())
    }

    pub fn encrypt(
        &mut self,
        remote: &ProtocolAddress,
        plaintext: &[u8],
    ) -> Result<(CiphertextMessageType, Vec<u8>)> {
        let mut rng = rand::rng();
        let local = Self::address(remote.name())?;
        let message = block(message_encrypt(
            plaintext,
            remote,
            &local,
            &mut self.session_store,
            &mut self.identity_store,
            std::time::SystemTime::now(),
            &mut rng,
        ))?;
        Ok((message.message_type(), message.serialize().to_vec()))
    }

    pub fn decrypt(
        &mut self,
        remote: &ProtocolAddress,
        kind: CiphertextMessageType,
        ciphertext: &[u8],
    ) -> Result<Vec<u8>> {
        let mut rng = rand::rng();
        let local = Self::address(remote.name())?;
        let message = match kind {
            CiphertextMessageType::PreKey => {
                CiphertextMessage::PreKeySignalMessage(PreKeySignalMessage::try_from(ciphertext)?)
            }
            CiphertextMessageType::Whisper => {
                CiphertextMessage::SignalMessage(SignalMessage::try_from(ciphertext)?)
            }
            other => return Err(anyhow!("不支持的密文类型: {other:?}")),
        };
        Ok(block(message_decrypt(
            &message,
            remote,
            &local,
            &mut self.session_store,
            &mut self.identity_store,
            &mut self.pre_key_store,
            &self.signed_pre_key_store,
            &mut self.kyber_pre_key_store,
            &mut rng,
        ))?)
    }
}

/// libsignal 的 store trait 是 `?Send` 且全部 async；这里用 current-thread
/// 运行时同步跑完（调用方本来就在 worker 线程）。
fn block<F: std::future::Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("创建 signal runtime 失败");
    runtime.block_on(future)
}

// ───────────────────────── Bundle 线格式 ─────────────────────────

/// `PreKeyBundle` 的可传输形式（JSON + base64），用于邮件头/IM 信令。
#[derive(serde::Serialize, serde::Deserialize)]
pub struct BundleWire {
    pub registration_id: u32,
    pub device_id: u8,
    pub pre_key_id: Option<u32>,
    pub pre_key_public: Option<String>,
    pub signed_pre_key_id: u32,
    pub signed_pre_key_public: String,
    pub signed_pre_key_signature: String,
    pub kyber_pre_key_id: u32,
    pub kyber_pre_key_public: String,
    pub kyber_pre_key_signature: String,
    pub identity_key: String,
}

impl BundleWire {
    pub fn from_bundle(bundle: &PreKeyBundle) -> Result<Self> {
        Ok(Self {
            registration_id: bundle.registration_id()?,
            device_id: u8::from(bundle.device_id()?),
            pre_key_id: bundle.pre_key_id()?.map(u32::from),
            pre_key_public: bundle
                .pre_key_public()?
                .map(|key| B64.encode(key.serialize())),
            signed_pre_key_id: u32::from(bundle.signed_pre_key_id()?),
            signed_pre_key_public: B64.encode(bundle.signed_pre_key_public()?.serialize()),
            signed_pre_key_signature: B64.encode(bundle.signed_pre_key_signature()?),
            kyber_pre_key_id: u32::from(bundle.kyber_pre_key_id()?),
            kyber_pre_key_public: B64.encode(bundle.kyber_pre_key_public()?.serialize()),
            kyber_pre_key_signature: B64.encode(bundle.kyber_pre_key_signature()?),
            identity_key: B64.encode(bundle.identity_key()?.serialize()),
        })
    }

    pub fn to_bundle(&self) -> Result<PreKeyBundle> {
        let identity_key = IdentityKey::decode(&B64.decode(&self.identity_key)?)?;
        let pre_key_public = self
            .pre_key_public
            .as_deref()
            .map(|value| B64.decode(value).map_err(anyhow::Error::from))
            .transpose()?
            .map(|bytes| PublicKey::deserialize(&bytes))
            .transpose()?;
        let pre_key = match (self.pre_key_id.map(PreKeyId::from), pre_key_public) {
            (Some(id), Some(key)) => Some((id, key)),
            _ => None,
        };
        let signed_public = PublicKey::deserialize(&B64.decode(&self.signed_pre_key_public)?)?;
        let kyber_public = kem::PublicKey::deserialize(&B64.decode(&self.kyber_pre_key_public)?)?;
        Ok(PreKeyBundle::new(
            self.registration_id,
            DeviceId::new(self.device_id).map_err(|e| anyhow!("device id: {e}"))?,
            pre_key,
            SignedPreKeyId::from(self.signed_pre_key_id),
            signed_public,
            B64.decode(&self.signed_pre_key_signature)?,
            KyberPreKeyId::from(self.kyber_pre_key_id),
            kyber_public,
            B64.decode(&self.kyber_pre_key_signature)?,
            identity_key,
        )?)
    }

    /// 放进邮件头的一行（base64url JSON）。
    pub fn to_header(&self) -> Result<String> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?))
    }

    pub fn from_header(value: &str) -> Result<Self> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        Ok(serde_json::from_slice(
            &URL_SAFE_NO_PAD.decode(value.trim())?,
        )?)
    }
}

impl Device {
    /// 生成自己的 bundle 线格式。
    pub fn bundle_wire(&mut self) -> Result<BundleWire> {
        BundleWire::from_bundle(&self.prekey_bundle()?)
    }

    /// 文本便捷封装：密文用 base64 传输。
    pub fn encrypt_base64(
        &mut self,
        remote: &ProtocolAddress,
        text: &str,
    ) -> Result<(String, String)> {
        let (kind, bytes) = self.encrypt(remote, text.as_bytes())?;
        let kind = match kind {
            CiphertextMessageType::PreKey => "prekey",
            CiphertextMessageType::Whisper => "whisper",
            other => return Err(anyhow!("不支持的密文类型: {other:?}")),
        };
        Ok((kind.to_owned(), B64.encode(bytes)))
    }

    pub fn decrypt_base64(
        &mut self,
        remote: &ProtocolAddress,
        kind: &str,
        body: &str,
    ) -> Result<String> {
        let kind = match kind {
            "prekey" => CiphertextMessageType::PreKey,
            "whisper" => CiphertextMessageType::Whisper,
            other => return Err(anyhow!("不支持的密文类型: {other}")),
        };
        let plain = self.decrypt(remote, kind, &B64.decode(body)?)?;
        String::from_utf8(plain).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alice_and_bob_roundtrip() {
        let base = tempfile::tempdir().unwrap();
        let mut alice = Device::open(base.path().join("alice")).unwrap();
        let mut bob = Device::open(base.path().join("bob")).unwrap();
        let alice_addr = Device::address("alice@gzus.edu.cn").unwrap();
        let bob_addr = Device::address("bob@gzus.edu.cn").unwrap();

        let bundle = bob.prekey_bundle().unwrap();
        alice.process_bundle(&bob_addr, &bundle).unwrap();

        let (kind, ciphertext) = alice.encrypt(&bob_addr, b"hello signal").unwrap();
        assert_eq!(kind, CiphertextMessageType::PreKey);
        let plain = bob.decrypt(&alice_addr, kind, &ciphertext).unwrap();
        assert_eq!(plain, b"hello signal");

        let (kind, ciphertext) = bob.encrypt(&alice_addr, b"reply").unwrap();
        let plain = alice.decrypt(&bob_addr, kind, &ciphertext).unwrap();
        assert_eq!(plain, b"reply");
    }

    #[test]
    fn survives_restart() {
        let base = tempfile::tempdir().unwrap();
        let alice_dir = base.path().join("alice");
        let bob_dir = base.path().join("bob");
        let alice_addr = Device::address("a").unwrap();
        let bob_addr = Device::address("b").unwrap();

        let mut bob = Device::open(&bob_dir).unwrap();
        let bundle = bob.prekey_bundle().unwrap();
        drop(bob);

        let mut alice = Device::open(&alice_dir).unwrap();
        alice.process_bundle(&bob_addr, &bundle).unwrap();
        let (kind, ciphertext) = alice.encrypt(&bob_addr, b"after restart").unwrap();
        drop(alice);

        let mut bob = Device::open(&bob_dir).unwrap();
        let plain = bob.decrypt(&alice_addr, kind, &ciphertext).unwrap();
        assert_eq!(plain, b"after restart");
    }

    #[test]
    fn bundle_wire_roundtrip_and_use() {
        let base = tempfile::tempdir().unwrap();
        let mut alice = Device::open(base.path().join("alice")).unwrap();
        let mut bob = Device::open(base.path().join("bob")).unwrap();
        let bob_addr = Device::address("bob@gzus.edu.cn").unwrap();
        let alice_addr = Device::address("alice@gzus.edu.cn").unwrap();

        let wire = bob.bundle_wire().unwrap();
        let header = wire.to_header().unwrap();
        let parsed = BundleWire::from_header(&header).unwrap();
        let bundle = parsed.to_bundle().unwrap();
        alice.process_bundle(&bob_addr, &bundle).unwrap();

        let (kind, body) = alice.encrypt_base64(&bob_addr, "hi bob").unwrap();
        assert_eq!(kind, "prekey");
        let text = bob.decrypt_base64(&alice_addr, &kind, &body).unwrap();
        assert_eq!(text, "hi bob");
    }

    #[test]
    fn identity_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let first = Device::open(&dir).unwrap();
        let key = first.identity_store.identity_key();
        let second = Device::open(&dir).unwrap();
        assert_eq!(second.identity_store.identity_key(), key);
    }
}
