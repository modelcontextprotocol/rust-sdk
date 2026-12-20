//! Guards the cost of decoding a large result through the untagged `ServerResult`.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use rmcp::model::ServerResult;
use serde_json::{Value, json};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: every request is forwarded unchanged to `System`.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was allocated by `System` with this `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const ROWS: usize = 500;

/// Every copy of the payload allocates at least once per row. The untagged enum
/// buffers the payload once, and a variant that buffers it again doubles that.
const MAX_PROBING_ALLOCATIONS: usize = ROWS * 3 / 2;

fn allocations<T>(decode: impl FnOnce() -> T) -> usize {
    let before = ALLOCATIONS.get();
    let decoded = decode();
    let count = ALLOCATIONS.get() - before;
    drop(decoded);
    count
}

fn tool_result() -> Value {
    let rows: Vec<Value> = (0..ROWS)
        .map(|id| json!({"id": id, "name": format!("row-{id}"), "active": true}))
        .collect();
    json!({
        "content": [{"type": "text", "text": "ok"}],
        "structuredContent": {"rows": rows},
        "isError": false
    })
}

#[test]
fn call_tool_result_is_buffered_once_when_decoded_as_server_result() {
    let text = tool_result().to_string();

    // Decoding into `Value` builds the payload exactly once.
    let baseline = allocations(|| serde_json::from_str::<Value>(&text).unwrap());
    let decoded = allocations(|| serde_json::from_str::<ServerResult>(&text).unwrap());

    assert!(
        decoded < baseline + MAX_PROBING_ALLOCATIONS,
        "{decoded} allocations as `ServerResult`, {baseline} as `Value`"
    );
}

#[test]
fn completed_get_task_result_is_buffered_once_when_decoded_as_server_result() {
    let text = json!({
        "resultType": "complete",
        "taskId": "task-1",
        "status": "completed",
        "createdAt": "2025-11-25T10:30:00Z",
        "lastUpdatedAt": "2025-11-25T10:40:00Z",
        "ttlMs": null,
        "isError": false,
        "result": tool_result()
    })
    .to_string();

    // Decoding into `Value` builds the payload exactly once.
    let baseline = allocations(|| serde_json::from_str::<Value>(&text).unwrap());
    let decoded = allocations(|| {
        let result = serde_json::from_str::<ServerResult>(&text).unwrap();
        assert!(matches!(result, ServerResult::GetTaskResult(_)));
        result
    });

    assert!(
        decoded < baseline + MAX_PROBING_ALLOCATIONS,
        "{decoded} allocations as `ServerResult`, {baseline} as `Value`"
    );
}
