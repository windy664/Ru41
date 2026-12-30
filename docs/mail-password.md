# 邮箱密码自动维护（ehall → 邮件）

学校邮箱主密码有「超过 85 天未修改」的提醒，独立密码开关关闭后
IMAP/SMTP 直接用主密码。人工流程是：

1. 办事大厅提交「修改邮箱密码申请」；
2. 等审批结束，在 BPM 审批意见里抄重置密码；
3. 登录网页邮箱改密码；
4. 把新密码填回 Ru41。

现在这条链做成了可调度任务 `mail-password`（`src/app/mail_password.rs`）。

## 一轮做什么

```
现有密码能登录 IMAP？ ──能──> 结束（有遗留 pending 就清掉）
        │不能
        ▼
提交 ehall「修改邮箱密码申请」（表单只有一个确认勾选）
        ▼
轮询 BPM rule 页 / 「我发起的流程」，取审批意见里的重置密码
        ▼
用重置密码登录网页邮箱 → 改随机 16 位强密码 → 关闭「客户端独立密码」
        ▼
新密码写 data/mail/password.txt（0600）+ 凭据库（label=mail-password）
```

任何一个环节没就绪（审批未结束、密码还没回填）都只返回 `waiting`，
**不会重复提交申请**；状态落在 `records` 的 `kind=mail_password / id=state`
（CAS 写，避免时间永远停第一次）。

## 命令

```bash
# 只看状态：密码能用就什么都不做，不提交、不改密
ru41 mail-password run --dry-run

# 跑一轮（密码不可用才提交申请/改密）
ru41 mail-password run

# 强制走一遍（调试用；会真的提交申请并改密）
ru41 mail-password run --force
```

引擎里是内建 job，间隔 6 小时：

```bash
ru41 engine run --jobs mail-password
ru41 schedule run mail-password --interval-secs 21600
```

## 依赖与凭证

- ehall：复用 `[sources.jwxt]` 的 CAS 账密 / TGT（`RU41_JWXT_USERNAME` /
  `RU41_JWXT_PASSWORD`），与办事卡片一致；
- 邮件：`[mail]` 的账号（`RU41_MAIL_USER`）+ 密码（文件或 `RU41_MAIL_PASSWORD`）；
- 网页邮箱地址可用 `RU41_SMAIL_BASE` 覆盖（默认 `https://smail.gzus.edu.cn`）。

## 密码来源与生效

`MailAccount` 每次连接前重新解析密码，顺序：

1. `data/mail/password.txt`（自动改密写入，**优先**）；
2. 环境变量 `RU41_MAIL_PASSWORD`。

所以自动改密写文件后，**serve 不用重启**，下一次 IMAP 连接就用新密码。
要退回手填密码，删掉 `password.txt` 即可。

## 已知限制与风险

- **改密会真的换掉网页主密码**：新密码在凭据库里（`ru41 secret list` 可见
  `mail-password`），需要人工登录网页时用 `ru41 secret get --allow-plain` 取；
- 亿邮密码连续输错 3 次会锁定登录权限（审批意见里也这么写），所以任务
  **只在 IMAP 验证失败时才动手**，不会定时轮换；
- 重置密码是否需要「首次登录强制改密」取决于学校策略；任务总是尝试改成
  随机密码，改密失败则退回重置密码（能登录 IMAP 才落盘）；
- 审批是人工环节：`waiting` 可能持续到审批人处理完，属正常；
- 网页登录若被要求短信/验证码 MFA，自动流程会失败并在下一轮重试。

## 验证

```bash
# 纯逻辑（审批意见密码提取、申请列表排序、密码生成、XOR 编码）
cargo test --lib mail_password
cargo test --lib smail

# 真实链路的只读检查
ru41 mail-password run --dry-run
```
