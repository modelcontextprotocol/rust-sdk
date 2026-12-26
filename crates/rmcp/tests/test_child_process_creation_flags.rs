//! `TokioChildProcessBuilder::creation_flags` reaches the child on Windows, with and without
//! the job object that `process_tree_cleanup` adds.
#![cfg(all(windows, feature = "client", feature = "transport-child-process"))]

use rmcp::transport::{
    ConfigureCommandExt, TokioChildProcess, Transport,
    child_process::{TokioChildProcessBuilder, process_wrap::tokio as wrap},
};
use tokio::process::Command;

// A priority class is a creation flag that the child can read back about itself. A child inherits
// a lowered class from its parent, so these tests only use raised ones.
const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
const HIGH_PRIORITY_CLASS: u32 = 0x0000_0080;

/// A child that sends its own priority class in a logging notification, and exits.
fn child_reporting_priority() -> Command {
    Command::new("powershell").configure(|cmd| {
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "@{jsonrpc='2.0'; method='notifications/message'; params=@{level='info'; \
             data=(Get-Process -Id $PID).PriorityClass.ToString()}} | ConvertTo-Json -Compress",
        ]);
    })
}

async fn reported_priority(builder: TokioChildProcessBuilder) -> String {
    let (mut transport, _) = builder.spawn().unwrap();
    let message = serde_json::to_value(transport.receive().await.unwrap()).unwrap();
    message["params"]["data"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn flags_are_kept_with_process_tree_cleanup() {
    let builder = TokioChildProcess::builder(child_reporting_priority())
        .creation_flags(ABOVE_NORMAL_PRIORITY_CLASS);

    assert_eq!(reported_priority(builder).await, "AboveNormal");
}

#[tokio::test]
async fn flags_are_kept_without_process_tree_cleanup() {
    let builder = TokioChildProcess::builder(child_reporting_priority())
        .process_tree_cleanup(false)
        .creation_flags(ABOVE_NORMAL_PRIORITY_CLASS);

    assert_eq!(reported_priority(builder).await, "AboveNormal");
}

#[tokio::test]
async fn an_existing_wrapper_wins() {
    let mut command = wrap::CommandWrap::from(child_reporting_priority());
    command.wrap(wrap::CreationFlags(HIGH_PRIORITY_CLASS));
    let builder = TokioChildProcess::builder(command).creation_flags(ABOVE_NORMAL_PRIORITY_CLASS);

    assert_eq!(reported_priority(builder).await, "High");
}
