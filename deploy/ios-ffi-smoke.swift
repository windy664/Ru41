// iOS 侧 C ABI 的类型/签名冒烟：与 GZSpace 的 AppDelegate.runHeadlessOnce 同一套调用。
//
// 只在 macOS CI 上跑 `swiftc -typecheck`（不链接、不运行），目的：
// - 确认 `ru41_open` / `ru41_engine_run_once` / `ru41_free_string` / `ru41_close`
//   在 Swift 里按我们写的方式可编译；
// - 一旦头文件签名漂移（比如 `Ru41Handle **` 变了），这里先红。
//
// 真正的 AppDelegate 编译需要 GZSpace 仓库带 FFI podspec；见 docs/ffi-api.md §10.2。
import Foundation

func ru41HeadlessOnce(dbPath: String) -> [String: Any]? {
    var handle: OpaquePointer?
    let openJSON = #"{"db_path":"\#(dbPath)"}"#
    let openRC = openJSON.withCString { ru41_open($0, &handle) }
    guard openRC == 0, let handle else { return nil }
    defer { ru41_close(handle) }

    var out: UnsafeMutablePointer<CChar>?
    let request = #"{"timeout_secs":5,"min_gap_secs":0}"#
    let runRC = request.withCString { ru41_engine_run_once(handle, $0, &out) }
    guard let out else { return nil }
    defer { ru41_free_string(out) }
    guard runRC == 0 else { return nil }

    let text = String(cString: out)
    guard let data = text.data(using: .utf8) else { return nil }
    return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
}
