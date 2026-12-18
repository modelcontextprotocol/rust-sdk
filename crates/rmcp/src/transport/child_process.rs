use std::process::Stdio;

use futures::future::Future;
/// The version of `process-wrap` used by the child process transport.
///
/// This is a 3.x compatibility shim. The v4 child process API redesign plans to
/// remove this re-export along with the `process-wrap` types in the public API.
///
/// With the `client` and `transport-child-process` features enabled, use this
/// path to create wrappers accepted by [`TokioChildProcess::builder`].
///
/// ```
/// use rmcp::transport::child_process::{TokioChildProcess, process_wrap::tokio::CommandWrap};
///
/// let command = CommandWrap::with_new("my-mcp-server", |command| {
///     command.arg("--stdio");
/// });
/// let _builder = TokioChildProcess::builder(command);
/// ```
pub use process_wrap;
use process_wrap::tokio::{ChildWrapper, CommandWrap};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

use super::{
    RxJsonRpcMessage, Transport, TxJsonRpcMessage,
    async_rw::{AsyncRwTransport, DEFAULT_MAX_LINE_LENGTH},
};
use crate::RoleClient;

const MAX_WAIT_ON_DROP_SECS: u64 = 3;
/// The parts of a child process.
type ChildProcessParts = (
    Box<dyn ChildWrapper>,
    ChildStdout,
    ChildStdin,
    Option<ChildStderr>,
);

/// Extract the stdio handles from a spawned child.
/// Returns `(child, stdout, stdin, stderr)` where `stderr` is `Some` only
/// if the process was spawned with `Stdio::piped()`.
#[inline]
fn child_process(mut child: Box<dyn ChildWrapper>) -> std::io::Result<ChildProcessParts> {
    let child_stdin = match child.inner_mut().stdin().take() {
        Some(stdin) => stdin,
        None => return Err(std::io::Error::other("stdin was already taken")),
    };
    let child_stdout = match child.inner_mut().stdout().take() {
        Some(stdout) => stdout,
        None => return Err(std::io::Error::other("stdout was already taken")),
    };
    let child_stderr = child.inner_mut().stderr().take();
    Ok((child, child_stdout, child_stdin, child_stderr))
}

pub struct TokioChildProcess {
    child: ChildWithCleanup,
    transport: AsyncRwTransport<RoleClient, ChildStdout, ChildStdin>,
    /// The process group this transport created for the child, if it created one.
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
}

pub struct ChildWithCleanup {
    inner: Option<Box<dyn ChildWrapper>>,
}

impl Drop for ChildWithCleanup {
    fn drop(&mut self) {
        if let Some(mut inner) = self.inner.take() {
            // Start the kill here, not in the task below: a task spawned while the runtime shuts
            // down never runs, and outside a runtime there is nothing to spawn it on.
            if let Err(e) = inner.start_kill() {
                tracing::warn!("Error killing child process: {e}");
            }
            // With a running runtime, reap the child in the background so no zombie is left.
            // During shutdown or outside a runtime, tokio reaps it on a best-effort basis.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = inner.wait().await {
                        tracing::warn!("Error waiting for child process: {e}");
                    }
                });
            }
        }
    }
}

/// Wait up to `MAX_WAIT_ON_DROP_SECS` for the child to exit.
/// Returns `Ok(None)` if it is still running when the timeout expires.
async fn wait_for_exit(
    child: &mut Box<dyn ChildWrapper>,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let timeout = std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS);
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            tracing::info!("Child exited gracefully {}", status);
            Ok(Some(status))
        }
        Ok(Err(e)) => {
            tracing::warn!("Error waiting for child: {e}");
            Err(e)
        }
        Err(_) => Ok(None),
    }
}

/// Whether any process is left in the group. A descendant that has exited but has not been
/// reaped yet still counts, so this can stay true for a moment after the last one exits.
#[cfg(unix)]
fn process_group_exists(pgid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the group exists and that we may signal it.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Wait until `deadline` for the process group to empty.
/// Returns `false` if a process is still in it when the deadline passes.
#[cfg(unix)]
async fn wait_for_process_group_exit(pgid: libc::pid_t, deadline: tokio::time::Instant) -> bool {
    while process_group_exists(pgid) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    true
}

impl TokioChildProcess {
    /// Convenience: spawn with default `piped` stdio
    pub fn new(command: impl Into<CommandWrap>) -> std::io::Result<Self> {
        let (proc, _ignored) = TokioChildProcessBuilder::new(command).spawn()?;
        Ok(proc)
    }

    /// Builder entry-point allowing fine-grained stdio control.
    pub fn builder(command: impl Into<CommandWrap>) -> TokioChildProcessBuilder {
        TokioChildProcessBuilder::new(command)
    }

    /// Get the process ID of the child process.
    pub fn id(&self) -> Option<u32> {
        self.child.inner.as_ref()?.id()
    }

    /// Gracefully shutdown the child process
    ///
    /// This follows the stdio shutdown sequence from the MCP specification:
    /// close the transport to the child process (the server) and wait for it to
    /// exit; if it doesn't exit within the timeout, send `SIGTERM` (Unix only) and
    /// wait again; if it still doesn't exit, kill it.
    ///
    /// With [`TokioChildProcessBuilder::process_tree_cleanup`] enabled (the default), the
    /// signals go to everything the child started, and on Unix the sequence also continues
    /// while one of those processes is still running after the child itself has exited.
    pub async fn graceful_shutdown(&mut self) -> std::io::Result<()> {
        // The child stays in its cleanup guard until it has exited or been killed, so if this
        // future is cancelled partway through, dropping the transport still kills the child.
        let Some(child) = self.child.inner.as_mut() else {
            return Ok(());
        };
        self.transport.close().await?;

        // A launcher can exit and leave the server it started running, so on Unix the child
        // is only done once its process group is empty as well.
        #[cfg(unix)]
        let pgid = self.pgid;
        #[cfg(unix)]
        let descendants_running = || pgid.is_some_and(process_group_exists);
        #[cfg(not(unix))]
        let descendants_running = || false;

        #[cfg(unix)]
        let timeout = std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS);
        #[cfg(unix)]
        let deadline = tokio::time::Instant::now() + timeout;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut exited = wait_for_exit(child).await?.is_some();
        // A server whose launcher is already gone gets the rest of the same grace period to
        // finish on its own before any signal is sent.
        #[cfg(unix)]
        if let (true, Some(pgid)) = (exited, pgid) {
            wait_for_process_group_exit(pgid, deadline).await;
        }
        if exited && !descendants_running() {
            self.child.inner = None;
            return Ok(());
        }

        #[cfg(unix)]
        match child.signal(libc::SIGTERM) {
            Ok(()) => {
                // One deadline for the child and its group, so SIGKILL is not delayed twice.
                let deadline = tokio::time::Instant::now() + timeout;
                if !exited {
                    exited = wait_for_exit(child).await?.is_some();
                }
                let group_exited = match pgid {
                    Some(pgid) => wait_for_process_group_exit(pgid, deadline).await,
                    None => true,
                };
                if exited && group_exited {
                    self.child.inner = None;
                    return Ok(());
                }
            }
            Err(e) => tracing::warn!("Error sending SIGTERM to child: {e}"),
        }

        if exited && !descendants_running() {
            self.child.inner = None;
            return Ok(());
        }
        if let Err(e) = Box::into_pin(child.kill()).await {
            tracing::warn!("Error killing child: {e}");
            return Err(e);
        }
        self.child.inner = None;
        Ok(())
    }

    /// Take ownership of the inner child process
    pub fn into_inner(mut self) -> Option<Box<dyn ChildWrapper>> {
        self.child.inner.take()
    }
}

/// Builder for `TokioChildProcess` allowing custom `Stdio` configuration.
pub struct TokioChildProcessBuilder {
    cmd: CommandWrap,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
    max_line_length: usize,
    process_tree_cleanup: bool,
}

impl TokioChildProcessBuilder {
    fn new(cmd: impl Into<CommandWrap>) -> Self {
        Self {
            cmd: cmd.into(),
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::inherit(),
            max_line_length: DEFAULT_MAX_LINE_LENGTH,
            process_tree_cleanup: true,
        }
    }

    /// Override the child stdin configuration.
    pub fn stdin(mut self, io: impl Into<Stdio>) -> Self {
        self.stdin = io.into();
        self
    }
    /// Override the child stdout configuration.
    pub fn stdout(mut self, io: impl Into<Stdio>) -> Self {
        self.stdout = io.into();
        self
    }
    /// Override the child stderr configuration.
    pub fn stderr(mut self, io: impl Into<Stdio>) -> Self {
        self.stderr = io.into();
        self
    }

    /// Override the maximum size of a single line read from the child's stdout.
    ///
    /// Defaults to [`DEFAULT_MAX_LINE_LENGTH`]. See
    /// [`AsyncRwTransport::with_max_line_length`] for details on behaviour
    /// when the limit is exceeded.
    pub fn max_line_length(mut self, max_line_length: usize) -> Self {
        debug_assert!(
            max_line_length > 0,
            "max_line_length must be greater than zero"
        );
        self.max_line_length = max_line_length;
        self
    }

    /// Choose whether shutdown also stops the processes the child started. Defaults to `true`.
    ///
    /// A launcher such as `npx` or a shell script keeps the real server as its own child. To
    /// reach that server, the child is spawned as the leader of a new process group on Unix
    /// and in a job object on Windows, and the `SIGTERM` and kill steps of
    /// [`TokioChildProcess::graceful_shutdown`], and the kill on drop, apply to all of it.
    ///
    /// Nothing is added when the command already carries a `ProcessGroup`, `ProcessSession`
    /// or `JobObject` wrapper. Pass `false` if the command sets up its own session or group
    /// some other way, for example with `setsid` in a `pre_exec` hook, which fails for a
    /// process that is already a group leader.
    ///
    /// On Unix a child in its own process group does not receive the terminal's `Ctrl+C`.
    /// A client that exits on `SIGINT` without running destructors leaves such a child to
    /// notice its closed stdin. Pass `false` to keep the child in the client's group.
    pub fn process_tree_cleanup(mut self, enabled: bool) -> Self {
        self.process_tree_cleanup = enabled;
        self
    }

    /// Spawn the child process. Returns the transport plus an optional captured stderr handle.
    pub fn spawn(mut self) -> std::io::Result<(TokioChildProcess, Option<ChildStderr>)> {
        #[cfg(unix)]
        let created_process_group = self.process_tree_cleanup
            && !self.cmd.has_wrap::<process_wrap::tokio::ProcessGroup>()
            && !self.cmd.has_wrap::<process_wrap::tokio::ProcessSession>();
        #[cfg(unix)]
        if created_process_group {
            self.cmd.wrap(process_wrap::tokio::ProcessGroup::leader());
        }
        #[cfg(windows)]
        if self.process_tree_cleanup && !self.cmd.has_wrap::<process_wrap::tokio::JobObject>() {
            self.cmd.wrap(process_wrap::tokio::JobObject);
        }

        self.cmd
            .command_mut()
            .stdin(self.stdin)
            .stdout(self.stdout)
            .stderr(self.stderr);

        let (child, stdout, stdin, stderr_opt) = child_process(self.cmd.spawn()?)?;

        let transport =
            AsyncRwTransport::new(stdout, stdin).with_max_line_length(self.max_line_length);
        // The leader's PID is the ID of the group it leads.
        #[cfg(unix)]
        let pgid = created_process_group
            .then(|| child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
            .flatten();
        let proc = TokioChildProcess {
            child: ChildWithCleanup { inner: Some(child) },
            transport,
            #[cfg(unix)]
            pgid,
        };
        Ok((proc, stderr_opt))
    }
}

impl Transport<RoleClient> for TokioChildProcess {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.graceful_shutdown()
    }
}

pub trait ConfigureCommandExt {
    fn configure(self, f: impl FnOnce(&mut Self)) -> Self;
}

impl ConfigureCommandExt for tokio::process::Command {
    fn configure(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}

/// Resolve the absolute path to an executable using the system `PATH`,
/// then return a [`tokio::process::Command`] pointing at it.
///
/// This is especially useful on Windows where `.cmd` / `.exe` shim scripts
/// (e.g. `npx.cmd`) are not reliably found by [`tokio::process::Command`]
/// without a fully-qualified path.
///
/// # Example
/// ```rust,no_run
/// use rmcp::transport::{which_command, ConfigureCommandExt};
///
/// # fn example() -> std::io::Result<()> {
/// let cmd = which_command("npx")?
///     .configure(|cmd| {
///         cmd.arg("-y").arg("@modelcontextprotocol/server-everything");
///     });
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "which-command")]
pub fn which_command(
    name: impl AsRef<std::ffi::OsStr>,
) -> std::io::Result<tokio::process::Command> {
    let resolved = which::which(name.as_ref())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e))?;
    Ok(tokio::process::Command::new(resolved))
}

#[cfg(feature = "which-command")]
#[cfg(test)]
mod tests_which {
    #[test]
    fn which_command_resolves_known_binary() {
        // `ls` exists on every Unix system, `cmd` on Windows
        #[cfg(unix)]
        let result = super::which_command("ls");
        #[cfg(windows)]
        let result = super::which_command("cmd");

        assert!(result.is_ok());
    }

    #[test]
    fn which_command_fails_for_nonexistent() {
        let result = super::which_command("this_binary_definitely_does_not_exist_12345");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
}

#[cfg(test)]
mod tests_drop {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use tokio::process::Command;

    use super::*;

    /// A server that does not exit when its stdin closes, and writes nothing.
    fn unresponsive_server() -> Command {
        #[cfg(windows)]
        let command = Command::new("powershell").configure(|cmd| {
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
        });
        #[cfg(not(windows))]
        let command = Command::new("sleep").configure(|cmd| {
            cmd.arg("30");
        });
        command
    }

    /// Spawn [`unresponsive_server`] with its stderr on a pipe, which closes when the server
    /// exits. The receiver gets the time at which that happened.
    fn spawn_unresponsive_server() -> (TokioChildProcess, mpsc::Receiver<Instant>) {
        let (mut stderr, stderr_writer) = std::io::pipe().unwrap();
        let (child_process, _) = TokioChildProcess::builder(unresponsive_server())
            .stderr(stderr_writer)
            .spawn()
            .unwrap();
        let (exited_tx, exited_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            let _ = exited_tx.send(Instant::now());
        });
        (child_process, exited_rx)
    }

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A runtime that shuts down drops its tasks, so a transport owned by one, as a client
    /// service's is, must still kill the child. On Windows the shutdown also waits for the
    /// pending read of the child's stdout, so it lasts until the child exits.
    #[test]
    fn test_tokio_child_process_dropped_by_runtime_shutdown_kills_the_child() {
        let runtime = current_thread_runtime();
        let exited = runtime.block_on(async {
            let (mut child_process, exited) = spawn_unresponsive_server();
            tokio::spawn(async move {
                let _ = child_process.receive().await;
                std::future::pending::<()>().await
            });
            // Let the task start reading.
            tokio::time::sleep(Duration::from_millis(100)).await;
            exited
        });

        let dropped_at = Instant::now();
        drop(runtime);
        let exited_at = exited
            .recv_timeout(Duration::from_secs(10))
            .expect("the child kept running after its runtime shut down");
        let exited_after = exited_at.duration_since(dropped_at);
        assert!(
            exited_after < Duration::from_secs(10),
            "the child was not killed when its runtime shut down, it exited {exited_after:?} later"
        );
    }

    #[test]
    fn test_tokio_child_process_dropped_outside_a_runtime_kills_the_child() {
        let runtime = current_thread_runtime();
        let (child_process, exited) = runtime.block_on(async { spawn_unresponsive_server() });
        drop(runtime);

        drop(child_process);
        exited
            .recv_timeout(Duration::from_secs(10))
            .expect("the child kept running after the transport was dropped outside a runtime");
    }
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use tokio::process::Command;

    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rmcp-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Read the PID a test script wrote to `pid_file` once it was up.
    async fn read_pid(pid_file: &std::path::Path) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match tokio::fs::read_to_string(pid_file).await {
                    Ok(pid) if pid.ends_with('\n') => break pid.trim().to_owned(),
                    _ => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("the script did not write its PID file")
    }

    /// Whether `pid` is a live process. A zombie has already exited and is only waiting to
    /// be reaped, which `ps -p` alone would report as present.
    async fn is_running(pid: &str) -> bool {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .await
            .unwrap();
        let stat = String::from_utf8_lossy(&output.stdout);
        let stat = stat.trim();
        output.status.success() && !stat.is_empty() && !stat.starts_with('Z')
    }

    #[tokio::test]
    async fn test_tokio_child_process_drop() {
        let r = TokioChildProcess::new(Command::new("sleep").configure(|cmd| {
            cmd.arg("30");
        }));
        assert!(r.is_ok());
        let child_process = r.unwrap();
        let id = child_process.id();
        assert!(id.is_some());
        let id = id.unwrap();
        // Drop the child process
        drop(child_process);
        // Wait a moment to allow the cleanup task to run
        tokio::time::sleep(std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS + 1)).await;
        // Check if the process is still running
        let status = Command::new("ps")
            .arg("-p")
            .arg(id.to_string())
            .status()
            .await;
        match status {
            Ok(status) => {
                assert!(
                    !status.success(),
                    "Process with PID {} is still running",
                    id
                );
            }
            Err(e) => {
                panic!("Failed to check process status: {}", e);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown_sends_sigterm_before_kill() {
        // A server that ignores stdin EOF but exits cleanly on SIGTERM, recording that it did.
        let marker = std::env::temp_dir().join(format!(
            "rmcp-sigterm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "trap 'echo term > \"{}\"; exit 0' TERM; while :; do sleep 0.1; done",
            marker.display()
        );
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c").arg(&script);
        }))
        .unwrap();

        let started = std::time::Instant::now();
        child_process.graceful_shutdown().await.unwrap();

        assert!(
            marker.exists(),
            "child was killed without receiving SIGTERM first"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2 * MAX_WAIT_ON_DROP_SECS),
            "child exited on SIGTERM, so the kill timeout should not be reached"
        );
        let _ = std::fs::remove_file(&marker);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_tokio_child_process_cancelled_graceful_shutdown_still_cleans_up() {
        // A server that ignores both stdin EOF and SIGTERM.
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c")
                .arg("trap '' TERM; while :; do sleep 0.1; done");
        }))
        .unwrap();
        let id = child_process.id().unwrap();

        // Cancel the shutdown during the second wait, after SIGTERM and before the kill.
        let shutdown = tokio::time::timeout(
            std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS + 1),
            child_process.graceful_shutdown(),
        )
        .await;
        assert!(
            shutdown.is_err(),
            "shutdown should still be waiting when the timeout fires"
        );

        // Dropping the transport must still clean the child up.
        drop(child_process);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let status = Command::new("ps")
            .arg("-p")
            .arg(id.to_string())
            .status()
            .await
            .unwrap();
        assert!(
            !status.success(),
            "Process with PID {} survived a cancelled graceful_shutdown",
            id
        );
    }

    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown_kills_a_launched_server() {
        // A launcher that keeps the server as its own child, as `npx` does. The server ignores
        // both stdin EOF and the launcher's exit.
        let pid_file = temp_path("launched");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c").arg(script);
        }))
        .unwrap();
        let server_pid = read_pid(&pid_file).await;

        child_process.graceful_shutdown().await.unwrap();
        let _ = tokio::fs::remove_file(&pid_file).await;

        assert!(
            !is_running(&server_pid).await,
            "Server with PID {server_pid} outlived its launcher"
        );
    }

    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown_kills_a_server_that_ignores_sigterm() {
        // The launcher exits on SIGTERM, but the server it started ignores it. The launcher
        // being gone must not end the shutdown before the server is killed.
        let pid_file = temp_path("stubborn");
        // `\$\$` reaches the inner shell as `$$`, so the file holds the server's own PID.
        let server = format!(
            "trap '' TERM; echo \\$\\$ > '{}'; while :; do sleep 0.1; done",
            pid_file.display()
        );
        let script = format!("sh -c \"{server}\" >/dev/null 2>&1 & wait");
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c").arg(script);
        }))
        .unwrap();
        let launcher_pid = child_process.id().unwrap().to_string();
        let server_pid = read_pid(&pid_file).await;
        assert_ne!(server_pid, launcher_pid);

        child_process.graceful_shutdown().await.unwrap();
        let _ = tokio::fs::remove_file(&pid_file).await;

        let survived = is_running(&server_pid).await;
        if survived {
            let _ = Command::new("kill")
                .args(["-9", &server_pid])
                .status()
                .await;
        }
        assert!(
            !survived,
            "Server with PID {server_pid} survived by ignoring SIGTERM"
        );
    }

    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown_lets_a_launched_server_finish() {
        // The launcher exits straight away. The server it started needs a moment after stdin
        // EOF to finish, and must get that moment before any signal is sent.
        let pid_file = temp_path("finishing");
        let done_file = temp_path("finished");
        // `\$\$` reaches the inner shell as `$$`, so the file holds the server's own PID.
        let server = format!(
            "trap 'exit 1' TERM; echo \\$\\$ > '{}'; cat >/dev/null; sleep 0.5; echo done > '{}'",
            pid_file.display(),
            done_file.display()
        );
        // The server reads the launcher's stdin through fd 3, since a background command
        // would otherwise get /dev/null.
        let script = format!("exec 3<&0; sh -c \"{server}\" <&3 3<&- >/dev/null 2>&1 &");
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c").arg(script);
        }))
        .unwrap();
        let server_pid = read_pid(&pid_file).await;

        child_process.graceful_shutdown().await.unwrap();
        let finished = tokio::fs::try_exists(&done_file).await.unwrap();
        let _ = tokio::fs::remove_file(&pid_file).await;
        let _ = tokio::fs::remove_file(&done_file).await;

        assert!(
            finished,
            "Server with PID {server_pid} was signalled before it could finish on its own"
        );
    }

    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown_kills_a_stubborn_child_on_time() {
        // A directly spawned server that ignores stdin EOF and SIGTERM. It is alone in its
        // group, so the group must not add a third wait before SIGKILL.
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c")
                .arg("trap '' TERM; while :; do sleep 0.1; done");
        }))
        .unwrap();
        // Give the shell a moment to install the trap.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let started = std::time::Instant::now();
        child_process.graceful_shutdown().await.unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(2 * MAX_WAIT_ON_DROP_SECS * 1000 + 1500),
            "shutdown took {elapsed:?}, longer than the two grace periods"
        );
    }

    #[tokio::test]
    async fn test_tokio_child_process_tree_cleanup_can_be_disabled() {
        let (mut child_process, _) =
            TokioChildProcess::builder(Command::new("sleep").configure(|cmd| {
                cmd.arg("30");
            }))
            .process_tree_cleanup(false)
            .spawn()
            .unwrap();
        let pid = libc::pid_t::try_from(child_process.id().unwrap()).unwrap();

        // SAFETY: getpgid only reads the process group of an existing process.
        let (child_group, own_group) = unsafe { (libc::getpgid(pid), libc::getpgid(0)) };
        assert_eq!(
            child_group, own_group,
            "the child should stay in the client's process group"
        );

        child_process.graceful_shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown() {
        let r = TokioChildProcess::new(Command::new("sleep").configure(|cmd| {
            cmd.arg("30");
        }));
        assert!(r.is_ok());
        let mut child_process = r.unwrap();
        let id = child_process.id();
        assert!(id.is_some());
        let id = id.unwrap();
        child_process.graceful_shutdown().await.unwrap();
        // Wait a moment to allow the cleanup task to run
        tokio::time::sleep(std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS + 1)).await;
        // Check if the process is still running
        let status = Command::new("ps")
            .arg("-p")
            .arg(id.to_string())
            .status()
            .await;
        match status {
            Ok(status) => {
                assert!(
                    !status.success(),
                    "Process with PID {} is still running",
                    id
                );
            }
            Err(e) => {
                panic!("Failed to check process status: {}", e);
            }
        }
    }
}
