#ifndef RU41_FFI_H
#define RU41_FFI_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct Ru41Handle Ru41Handle;

/* 事件回调；event_json 只在回调期间有效，前端必须复制。 */
typedef void (*ru41_event_cb)(const char *event_json, void *user_data);

/* 启动时先对版本；不匹配就拒绝加载。 */
uint32_t ru41_abi_version(void);

/* 打开一个瘦核心句柄。config_json 可为 NULL/空串（使用默认配置）。
 * 失败时 *out_handle 置 NULL。 */
int32_t ru41_open(const char *config_json, Ru41Handle **out_handle);

/* 同步调用。必须在后台 isolate/线程调用，禁止 UI 线程。
 * 成功：out_resp = 与 HTTP 相同的 JSON body；失败：错误 JSON。
 * 返回字符串必须用 ru41_free_string 释放。 */
int32_t ru41_call(Ru41Handle *handle, const char *request_json, char **out_resp);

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

int32_t ru41_unsubscribe(Ru41Handle *handle, uint64_t sub_id);

#ifdef __cplusplus
}
#endif

#endif /* RU41_FFI_H */
