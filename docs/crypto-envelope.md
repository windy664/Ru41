# 后量子端到端信封（PQC）

2026-12-30 起，两条「我们自己能控制格式」的通道启用端到端加密：

1. **智慧树自建群**（会话 id 以 `@TGS#` 开头；课程群保持明文，官方前端要能读）；
2. **广软内部邮件**（收件人是本校域，且 local part 不是 `postmaster`）。

其他通道（课程群、学习通消息、外域邮件、官网前端）**不做加密**，避免官方客户端读不了。

## 算法

| 环节 | 选择 |
|---|---|
| 密钥交换 | `X25519`（临时密钥）**混合** `ML-KEM-768`（FIPS 203） |
| 派生 | `HKDF-SHA256`，info = `ru41-pqc-v1` |
| 加密 | `XChaCha20-Poly1305`（24B 随机 nonce，AAD 绑定上下文） |
| 签名 | `Ed25519`（设备身份；后续可加 ML-DSA 双签） |

这不是 QKD（需要量子硬件）；是软件层面能做到的抗「先存后解」。

## 信封格式

```text
RU41ENC1:<base64url(JSON)>
{
  "v": 1,
  "alg": "x25519+mlkem768/xchacha20poly1305+ed25519",
  "kid": "<设备指纹前 16 hex>",
  "eph": "<临时 X25519 公钥>",
  "kem": "<ML-KEM-768 封装密文>",
  "nonce": "<24B>",
  "ct": "<密文>",
  "spk": "<Ed25519 公钥>",
  "sig": "<对 v|alg|kid|eph|kem|nonce|ct 的签名>"
}
```

AAD（防跨通道重放）：

- 智慧树：`zhs:<会话 id>`
- 邮件：`mail:<对端地址>`

## 密钥

- 路径：`$RU41_CRYPTO_IDENTITY` → `$RU41_HOME/data/pqc/identity.json`
  → `/data/pqc/identity.json` → `.ru41/pqc/identity.json`；
- 首次使用自动生成，权限 `0600`；
- 只含本机私钥（X25519 / ML-KEM / Ed25519），**不进 git、不进网盘、不进日志**；
- 迁移/备份：跟 `state.db` 一起备份，否则历史密文无法再解。

## 开关

```bash
RU41_CRYPTO=0    # 临时关闭（自建群/内部邮件退回明文，仅调试用）
```

## 行为

- 发送失败（加密出错）**不会回落明文**，直接报错；
- 收到信封但无法解密（换设备/密钥丢失）显示 `[加密消息：无法解密]`，不泄露密文；
- 课程群、外域邮件、学习通消息不受影响。

## 测试

```bash
cargo test --manifest-path crates/ru41-crypto/Cargo.toml   # 6 条：往返/AAD/篡改/换设备/持久化
cargo test --lib mail                                      # 含信封解密渲染
```
