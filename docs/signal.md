# Signal 1:1 会话（libsignal，AGPL-3.0）

2026-12-30 选型结论：**1:1 + 后量子（PQXDH）** 用 Signal 官方的
`libsignal-protocol`。它目前是唯一大规模上线的「1:1 + PQC」实现。

## 为什么是 AGPL

`libsignal` 是 **AGPL-3.0-only**。一旦链接，分发时整个程序按 AGPL 开源
（网络服务也算）。本仓库因此加入 `LICENSE`（AGPL-3.0）并把
`Cargo.toml` 的 license 设为 `AGPL-3.0-only`。

不能接受 AGPL 时的替代：`openmls`（MIT，MLS）或 `vodozemac`
（Apache-2.0，Olm/Megolm）。

## 这个 crate 做什么

`crates/ru41-signal`：

| 能力 | 说明 |
|---|---|
| 设备身份 | `IdentityKeyPair` + registration id，落盘 `identity.json`（0600） |
| 预密钥 | 一次性预密钥 / 签名预密钥 / Kyber 预密钥，各自一个目录 |
| 会话 | `SessionRecord` 落盘 `sessions/<地址>.bin`，重启不丢 |
| 建立会话 | `Device::process_bundle(remote, &PreKeyBundle)` |
| 加密/解密 | `Device::encrypt` / `Device::decrypt`，自动处理 PreKey/Whisper |
| 身份信任 | TOFU：`identities.json` 记录对端身份公钥，变更会返回 `ReplacedExisting` |

已做：

- **Bundle 线格式** `BundleWire`（JSON + base64，可放邮件头 `X-Ru41-Signal-Bundle`）；
- `Device::bundle_wire()` / `encrypt_base64` / `decrypt_base64`（prekey/whisper 自动区分）。

未做（下一步）：
- 把内部邮件 1:1 通道从 `ru41-crypto` 信封切到 Signal 会话；
- 多设备（每设备一个身份 + 设备列表）。

## 测试

```bash
cargo test --manifest-path crates/ru41-signal/Cargo.toml
# 4 passed：Alice↔Bob 往返（PreKey → Whisper）、重启后仍能解密、身份稳定、Bundle 线格式往返
```

## 目录布局

```text
<root>/
├── identity.json        注册 id + 身份私钥
├── identities.json      已知对端身份公钥（TOFU）
├── sessions/<addr>.bin  会话记录
├── prekeys/<id>.bin
├── signed/<id>.bin
└── kyber/<id>.bin
```
