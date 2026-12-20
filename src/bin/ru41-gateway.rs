//! `ru41-gateway`：polymas 课程 AI 网关的宿主薄壳。
//!
//! 只做 argv 转发——装配、监听、子命令全部住在 `polymas::serve::main`，
//! 与 polymas 自己的 `polymas` 二进制是同一份实现。
//!
//! 为什么不在 Ru41 主进程里内嵌：网关要长期在线、能单独重启、单独看日志，
//! 和 worker 的生命周期解耦；这里只是把「谁编译它」收进 Ru41 的构建链，
//! 让信封修复能随 `cargo update -p polymas` 直接吃到。

fn main() {
    std::process::exit(polymas::serve::main(std::env::args().collect()));
}
