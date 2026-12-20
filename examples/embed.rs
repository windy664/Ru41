//! 在另一个 Rust 程序里嵌入 Ru41 的最小示例。
//!
//! 运行（需要本机已有可用的 `ru41.toml` 或默认配置）：
//!
//! ```bash
//! cargo run --example embed
//! ```
//!
//! 只想用 SQLite、不想要 HTTP/Postgres 依赖时：
//!
//! ```toml
//! ru41 = { path = "...", default-features = false }
//! ```

use ru41::{
    api::Ru41,
    domain::todo::{TodoInput, TodoPriority},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 与 CLI 相同的配置查找顺序：./ru41.toml → ~/.config/ru41 → /etc/ru41。
    // 插件按配置加载；不想加载插件用 Ru41::builder().load_plugins(false)。
    let ru41 = Ru41::open()?;

    let item = ru41.add_todo(TodoInput {
        title: "从 Rust SDK 写入的待办".into(),
        priority: TodoPriority::Normal,
        labels: vec!["sdk".into()],
        due_at: None,
        remind_at: None,
        source: None,
    })?;

    println!("created todo {} at {}", item.id, ru41.now());
    for todo in ru41.list_todos(ru41::domain::todo::TodoView::Inbox, 20)? {
        println!("- {}\t{}", todo.id, todo.title);
    }
    Ok(())
}
