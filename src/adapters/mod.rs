/// Agent 底座适配器：AgentBackend 的各类运行时实现。
pub mod agent;
/// ehall BPM 人员选择器数据源（传阅/选人名单）的解析与类型。
pub mod bpm_directory;
pub mod bpm_form;
/// 跨模块通用的外部信息来源协议（当前为 RSS/Atom feed）。
pub mod cas;
pub mod cas_login;
/// 学习通（超星）适配器：日程云端读写。
pub mod chaoxing;
pub mod chaoxing_sso;
/// 通用 cookie jar（联奕 CAS / 图书馆 / 学习通共用）。
pub mod cookie_jar;
/// 数据库适配器：TaskStore 的各类后端实现。
pub mod database;
pub mod ehall;
/// Embedding 适配器：ports::embedding::Embedder 的实现（本地 fastembed）。
pub mod embedding;
/// 学校邮箱（亿邮）协议适配：IMAP 收信 / SMTP 发信。
#[cfg(feature = "mail")]
pub mod mail;
pub mod notes;
pub mod qr;
/// 亿邮网页端（登录/独立密码/改密）HTTP 适配，邮件自动改密用。
#[cfg(feature = "mail")]
pub mod smail;
pub mod sources;
/// Vault 适配器：ports::Vault 的 git 工作副本实现。
pub mod vault;
pub mod vault_gix;
/// 智慧树（polymas）群聊只读适配器。
pub mod zhihuishu;
pub mod zhihuishu_login;
pub mod zhihuishu_tim;
