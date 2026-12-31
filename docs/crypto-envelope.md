# 后量子端到端信封（PQC）

2026-12-30 起，两条「我们自己能控制格式」的通道启用端到端加密：

1. **智慧树自建群**（会话 id 以 `@TGS#` 开头；课程群保持明文，官方前端要能读）；
2. **广软内部邮件**（收件人是本校域，且 local part 不是 `postmaster`）；
   自己发给自己的邮件现在会成为一个独立会话，就是手机 ↔ 电脑的多设备通道。

其他通道（课程群、学习通消息、外域邮件、官网前端）**不做加密**，避免官方客户端读不了。

## 算法

| 环节 | 选择 |
|---|---|
| 密钥交换 | `X25519`（临时密钥）**混合** `ML-KEM-768`（FIPS 203） |
| 多收件人 | 内容密钥随机生成，按收件人各封装一次（信封 `v2`） |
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

## 收件人公钥（内部邮件给他人）

- 每封我们发出的邮件都带一行头 `X-Ru41-Pubkey: <base64url(JSON)>`，内容是
  `{kid, x, kem, spk}`（X25519 / ML-KEM / Ed25519 公钥）；
- 收到的内部邮件若带这个头，自动记进 `mail_contacts.json`（与身份文件同目录，0600）；
- 发给**还没有公钥**的人时：
  1. 先自动发一封明文「公钥交换请求」（也带我们的公钥头）；
  2. 本次发送直接报错，不把明文内部邮件静默发出去；
  3. 对方用 ru41 客户端回一封信后，公钥自动学到，重发即可；
- 信封 `v2` 的每个收件人各有一条 `wrap`；正文只加密一次，收件人用自己的
  ML-KEM 私钥解出内容密钥。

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
cargo test --manifest-path crates/ru41-crypto/Cargo.toml   # 8 条：往返/AAD/篡改/换设备/持久化/多收件人/公钥头
cargo test --lib mail                                      # 含信封解密渲染
```


## 生产验证（2026-12-31）

```text
容器：ghcr.io/windy664/ru41:764a250…
平台：chaoxing / mail / zhihuishu
任务：32 个 job（25 ok / 7 未到点）
端口：4141 / 3001 / 9100 / 50001 全部 LISTEN

邮件：
  POST /messages/mail/conversations/<self>/messages  → 200
  发件箱原始正文：RU41ENC1:…（密文）
  历史接口：**[PQC 验证 …] 这是一封内部邮件…**（解密后明文）
  日志：[mail] 内部邮件已加密（kid=9df37b443d034b87，收件人 1，2767 字节）
        [mail] PQC 信封已解密（kid=9df37b443d034b87）

智慧树自建群 @TGS#1IG5LOLVB：
  POST …/messages → 200
  平台侧原始历史：RU41ENC1:…（密文，未解密前实测）
  历史接口：'[PQC 验证 …] 自建群消息应只以密文出现在平台上。'
  日志：[zhihuishu] 自建群消息已加密（kid=…，2561 字节）
        [zhihuishu] PQC 信封已解密（kid=…）

课程群：保持明文（单测 self_group_is_encrypted_course_group_is_not）。
