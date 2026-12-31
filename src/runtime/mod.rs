pub mod activity;
pub mod consumers;
pub mod dispatcher;
pub mod engine;
pub mod fanout;
/// 进程内本地栈（客户端形态：HTTP + Agent 执行器 + 可选引擎）。
#[cfg(feature = "http")]
pub mod local;
pub mod local_notify;
/// 邮箱密码自动维护 job（依赖 mail feature）。
#[cfg(feature = "mail")]
pub mod mail_password;
pub mod proactive;
pub mod remind;
pub mod worker;
