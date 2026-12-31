#ifndef RU41_FFI_H
#define RU41_FFI_H

/* Ru41 FFI ABI v2 */

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct Ru41Handle Ru41Handle;

/* 事件回调；event_json 只在回调期间有效，前端必须复制。 */
/* 回调只做唤醒；具体变化用 ru41_take_changes 取位掩码。
 * 没有借用载荷，异步 NativeCallable.listener 安全。 */
typedef void (*ru41_event_cb)(void *user_data);

/* change 位掩码 */
#define RU41_CHANGE_TODOS         (1u << 0)
#define RU41_CHANGE_CALENDAR      (1u << 1)
#define RU41_CHANGE_TASKS         (1u << 2)
#define RU41_CHANGE_INTERACTIONS  (1u << 3)

/* 启动时先对版本；不匹配就拒绝加载。 */
uint32_t ru41_abi_version(void);

/* 打开一个瘦核心句柄。config_json 可为 NULL/空串（使用默认配置）。
 * 失败时 *out_handle 置 NULL。 */
int32_t ru41_open(const char *config_json, Ru41Handle **out_handle);

/* 同步调用。必须在后台 isolate/线程调用，禁止 UI 线程。
 * 成功：out_resp = 与 HTTP 相同的 JSON body；失败：错误 JSON。
 * 返回字符串必须用 ru41_free_string 释放。 */
int32_t ru41_call(Ru41Handle *handle, const char *request_json, char **out_resp);

/* 平台后台入口：同步跑一轮引擎（抓取 + 到点提醒），返回账本摘要 JSON。
 *
 * request_json：{"jobs":["..."],"timeout_secs":120,"concurrency":4,"interval_secs":null}
 * 与 ru41_call 不同，它没有 10 秒看门狗——后台抓取经常要几十秒。
 * 返回字符串必须用 ru41_free_string 释放。 */
int32_t ru41_engine_run_once(Ru41Handle *handle, const char *request_json, char **out_resp);

/* 成功后句柄立即失效；失败（busy）时句柄仍有效。 */
int32_t ru41_close(Ru41Handle *handle);

/* 释放 ru41_call 分配的字符串。NULL 安全。 */
void ru41_free_string(char *s);

/* 订阅本地变更事件；回调可从任意后台线程到达。 */
int32_t ru41_subscribe(
    Ru41Handle *handle,
    ru41_event_cb cb,
    void *user_data,
    uint64_t *out_sub_id);

/* 取出并清零变更位掩码（RU41_CHANGE_* 的 OR）。回调内也可以安全调用。 */
uint32_t ru41_take_changes(Ru41Handle *handle);

int32_t ru41_unsubscribe(Ru41Handle *handle, uint64_t sub_id);

#ifdef __cplusplus
}
#endif

#endif /* RU41_FFI_H */
