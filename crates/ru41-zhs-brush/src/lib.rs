#![allow(clippy::all)] // 上游移植代码保留原实现，风格检查只对 main/新代码
//! 智慧树协议刷课内核（无浏览器 / 无 Tauri）。
pub mod ai_course;
pub mod cookies;
pub mod crypto;
pub mod error;
pub mod events;
pub mod hike;
pub mod login;
pub mod session;
pub mod zhidao;
