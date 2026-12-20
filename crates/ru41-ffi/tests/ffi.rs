//! FFI 契约冒烟测试：直接调用导出的 C ABI（不经 Dart）。

use ru41_ffi::{
    CHANGE_TODOS, Ru41Handle, ru41_abi_version, ru41_call, ru41_close, ru41_free_string, ru41_open,
    ru41_subscribe, ru41_take_changes, ru41_unsubscribe,
};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn c_string(text: &str) -> CString {
    CString::new(text).unwrap()
}

fn take_string(pointer: *mut c_char) -> String {
    assert!(!pointer.is_null());
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .unwrap()
        .to_owned();
    unsafe { ru41_free_string(pointer) };
    text
}

extern "C" fn on_event(user_data: *mut c_void) {
    let count = unsafe { &*(user_data as *const AtomicU32) };
    count.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn ffi_smoke_open_call_subscribe_close() {
    let _guard = TEST_LOCK.lock().unwrap();
    assert_eq!(ru41_abi_version(), 2);
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let config = c_string(&format!(r#"{{"db_path":"{}"}}"#, db.display()));
    let mut handle: *mut Ru41Handle = std::ptr::null_mut();
    let rc = unsafe { ru41_open(config.as_ptr(), &mut handle) };
    assert_eq!(rc, 0);
    assert!(!handle.is_null());

    let events = Arc::new(AtomicU32::new(0));
    let user_data = Arc::as_ptr(&events) as *mut c_void;
    let mut sub_id = 0_u64;
    assert_eq!(
        unsafe { ru41_subscribe(handle, Some(on_event), user_data, &mut sub_id) },
        0
    );
    assert!(sub_id > 0);

    let request = c_string(r#"{"method":"todos.create","params":{"title":"写周报"}}"#);
    let mut response: *mut c_char = std::ptr::null_mut();
    assert_eq!(
        unsafe { ru41_call(handle, request.as_ptr(), &mut response) },
        0
    );
    let body: serde_json::Value = serde_json::from_str(&take_string(response)).unwrap();
    let id = body["id"].as_str().unwrap().to_owned();
    assert_eq!(body["title"], "写周报");

    let request = c_string(r#"{"method":"todos.list","params":{"view":"all"}}"#);
    let mut response: *mut c_char = std::ptr::null_mut();
    assert_eq!(
        unsafe { ru41_call(handle, request.as_ptr(), &mut response) },
        0
    );
    let body: serde_json::Value = serde_json::from_str(&take_string(response)).unwrap();
    assert_eq!(body.as_array().unwrap().len(), 1);
    let changes = unsafe { ru41_take_changes(handle) };
    assert_eq!(changes & CHANGE_TODOS, CHANGE_TODOS);
    assert_eq!(unsafe { ru41_take_changes(handle) }, 0);

    let request = c_string(&format!(
        r#"{{"method":"todos.complete","params":{{"id":"{id}"}}}}"#
    ));
    let mut response: *mut c_char = std::ptr::null_mut();
    assert_eq!(
        unsafe { ru41_call(handle, request.as_ptr(), &mut response) },
        0
    );
    let body: serde_json::Value = serde_json::from_str(&take_string(response)).unwrap();
    assert_eq!(body["status"], "completed");

    let request = c_string(r#"{"method":"nope"}"#);
    let mut response: *mut c_char = std::ptr::null_mut();
    assert_ne!(
        unsafe { ru41_call(handle, request.as_ptr(), &mut response) },
        0
    );
    let body: serde_json::Value = serde_json::from_str(&take_string(response)).unwrap();
    assert_eq!(body["error"]["code"], "unknown_method");

    assert!(events.load(Ordering::SeqCst) >= 2);
    assert_eq!(unsafe { ru41_unsubscribe(handle, sub_id) }, 0);
    assert_eq!(unsafe { ru41_close(handle) }, 0);
}

#[test]
fn ffi_open_failure_sets_null_handle() {
    let _guard = TEST_LOCK.lock().unwrap();
    let config = c_string(r#"{"db_path": 42}"#);
    let mut handle: *mut Ru41Handle = std::ptr::null_mut();
    let rc = unsafe { ru41_open(config.as_ptr(), &mut handle) };
    assert_ne!(rc, 0);
    assert!(handle.is_null());
}
