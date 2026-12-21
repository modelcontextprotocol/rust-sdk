use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use rmcp::model::ClientJsonRpcMessage;

fn call_tool(c: &mut Criterion) {
    let json = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sum","arguments":{"a":1,"b":2}}}"#;
    let request: ClientJsonRpcMessage = serde_json::from_slice(json).unwrap();

    c.bench_function("tools/call serialize", |b| {
        b.iter(|| serde_json::to_vec(black_box(&request)).unwrap())
    });
    c.bench_function("tools/call deserialize", |b| {
        b.iter(|| serde_json::from_slice::<ClientJsonRpcMessage>(black_box(json)).unwrap())
    });
}

criterion_group!(benches, call_tool);
criterion_main!(benches);
