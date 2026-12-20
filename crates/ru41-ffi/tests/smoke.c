/*
 * Ru41 FFI C 冒烟测试（不依赖 Dart）。
 *
 * 构建（Linux）：
 *   cargo build --manifest-path crates/ru41-ffi/Cargo.toml --release
 *   cc crates/ru41-ffi/tests/smoke.c -I crates/ru41-ffi/include \
 *      -L crates/ru41-ffi/target/release -lru41_ffi -o /tmp/ru41-ffi-smoke
 *   LD_LIBRARY_PATH=crates/ru41-ffi/target/release /tmp/ru41-ffi-smoke
 *
 * ASan/valgrind 下跑一遍，确认每个返回串都释放、close 后不悬挂。
 */
#include "ru41_ffi.h"

#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int events = 0;

static void on_event(void *user_data) {
    (void)user_data;
    events++;
}

static char *call(Ru41Handle *handle, const char *request) {
    char *response = NULL;
    int32_t rc = ru41_call(handle, request, &response);
    assert(rc == 0);
    assert(response != NULL);
    return response; /* 调用方负责 ru41_free_string */
}

int main(void) {
    assert(ru41_abi_version() == 2);

    char dir[] = "/tmp/ru41-ffi-smoke-XXXXXX";
    assert(mkdtemp(dir) != NULL);
    char db[512];
    snprintf(db, sizeof(db), "%s/state.db", dir);

    char config[1024];
    snprintf(config, sizeof(config), "{\"db_path\":\"%s\"}", db);

    Ru41Handle *handle = NULL;
    int32_t rc = ru41_open(config, &handle);
    assert(rc == 0);
    assert(handle != NULL);

    uint64_t sub_id = 0;
    rc = ru41_subscribe(handle, on_event, NULL, &sub_id);
    assert(rc == 0);
    assert(sub_id > 0);

    char *response = call(handle,
        "{\"method\":\"todos.create\",\"params\":{\"title\":\"C smoke\"}}");
    assert(strstr(response, "\"title\":\"C smoke\"") != NULL);
    ru41_free_string(response);

    response = call(handle, "{\"method\":\"todos.list\",\"params\":{\"view\":\"all\"}}");
    assert(strstr(response, "C smoke") != NULL);
    ru41_free_string(response);

    /* 回调只唤醒；具体变化从 take_changes 取。 */
    uint32_t changes = ru41_take_changes(handle);
    assert((changes & RU41_CHANGE_TODOS) != 0);
    assert(ru41_take_changes(handle) == 0);

    /* 错误路径：未知方法必须返回非 0，并给出错误 JSON。 */
    char *bad = NULL;
    rc = ru41_call(handle, "{\"method\":\"nope\"}", &bad);
    assert(rc != 0);
    assert(bad != NULL);
    assert(strstr(bad, "unknown_method") != NULL);
    ru41_free_string(bad);

    assert(events > 0);
    assert(ru41_unsubscribe(handle, sub_id) == 0);
    assert(ru41_close(handle) == 0);
    printf("ok\n");
    return 0;
}
