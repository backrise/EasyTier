//! Shell, exec, and PTY execution for the embedded SSH server.
//!
//! A command with a requested PTY runs on a pseudo-terminal (so interactive
//! programs, job control, and window resizes work); a command without one runs
//! with piped standard streams, which is what `ssh host "cmd"` uses.
//!
//! `portable-pty` is used instead of raw `openpty` so the same code compiles on
//! Windows for development while still using the platform PTY (ConPTY /
//! `openpty`) on real targets.

use std::{
    io::{self, Read, Write},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

/// Everything needed to launch a shell or command.
#[derive(Clone, Debug)]
pub struct ShellRequest {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
}

/// Shared process handle for requests that arrive on other callbacks.
///
/// Cloning is cheap and every clone refers to the same process, which is what
/// lets a window-resize or signal request act on a command that a different
/// callback started.
#[derive(Clone, Default)]
pub struct CommandControl {
    /// Present only for a PTY command; used for terminal resizes.
    master: Option<Arc<Mutex<Box<dyn MasterPty + Send>>>>,
    kill: CancellationToken,
}

impl CommandControl {
    /// Applies a terminal window size. Only meaningful for a PTY command.
    pub fn resize(&self, rows: u16, cols: u16, pixel_width: u16, pixel_height: u16) {
        let Some(master) = &self.master else {
            return;
        };
        let size = PtySize {
            rows,
            cols,
            pixel_width,
            pixel_height,
        };
        let master = master
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = master.resize(size) {
            tracing::debug!(%error, "cannot resize pty");
        }
    }

    /// Requests termination. Safe to call more than once.
    pub fn kill(&self) {
        self.kill.cancel();
    }
}

/// A running process with its standard streams taken out for the SSH bridge.
pub struct RunningCommand {
    stdin: Option<Box<dyn AsyncWrite + Unpin + Send>>,
    stdout: Option<Box<dyn AsyncRead + Unpin + Send>>,
    stderr: Option<Box<dyn AsyncRead + Unpin + Send>>,
    control: CommandControl,
    exit_status: tokio::sync::oneshot::Receiver<i32>,
}

impl RunningCommand {
    /// The shared handle used by resize and signal requests.
    pub fn control(&self) -> CommandControl {
        self.control.clone()
    }

    /// Moves the process input end out for the copy task.
    pub fn take_stdin(&mut self) -> Option<Box<dyn AsyncWrite + Unpin + Send>> {
        self.stdin.take()
    }

    /// Moves the process output end out for the copy task.
    pub fn take_stdout(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.stdout.take()
    }

    /// Moves the process error end out, if the command has a separate one.
    pub fn take_stderr(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.stderr.take()
    }

    /// Waits for the process to exit and returns its exit code.
    pub async fn wait_exit_status(&mut self) -> i32 {
        (&mut self.exit_status).await.unwrap_or(1)
    }
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        self.control.kill();
    }
}

/// Spawns a command on a pseudo-terminal.
pub fn spawn_with_pty(
    request: &ShellRequest,
    term: &str,
    rows: u16,
    cols: u16,
) -> anyhow::Result<RunningCommand> {
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let builder = command_builder(request, term);
    let child = pair.slave.spawn_command(builder)?;
    // The slave handle is only needed to spawn; holding it would keep the
    // terminal open after the child exits.
    drop(pair.slave);

    let killer = child.clone_killer();
    let reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;

    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let kill = CancellationToken::new();
    let control = CommandControl {
        master: Some(Arc::new(Mutex::new(pair.master))),
        kill: kill.clone(),
    };

    tokio::task::spawn_blocking(move || {
        let mut child = child;
        let mut killer = killer;
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    break if status.success() {
                        0
                    } else {
                        status.exit_code() as i32
                    };
                }
                Ok(None) => {}
                Err(_) => break 1,
            }
            if kill.is_cancelled() {
                let _ = killer.kill();
                break match child.wait() {
                    Ok(status) if status.success() => 0,
                    Ok(status) => status.exit_code() as i32,
                    Err(_) => 1,
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let _ = exit_tx.send(code);
    });

    Ok(RunningCommand {
        stdin: Some(Box::new(BlockingWriter::spawn(writer))),
        stdout: Some(Box::new(BlockingReader::spawn(reader))),
        // A PTY merges stderr into the terminal stream.
        stderr: None,
        control,
        exit_status: exit_rx,
    })
}

/// Spawns a command with piped standard streams, for non-interactive exec.
pub fn spawn_with_pipes(
    request: &ShellRequest,
    term: Option<&str>,
) -> anyhow::Result<RunningCommand> {
    let mut command = tokio::process::Command::new(&request.program);
    command
        .args(&request.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Without a PTY the child must not inherit the sshd's own terminal.
        .kill_on_drop(true);
    for (key, value) in &request.env {
        command.env(key, value);
    }
    if let Some(term) = term {
        command.env("TERM", term);
    }
    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }

    let mut child = command.spawn()?;
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let kill = CancellationToken::new();
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    {
        let kill = kill.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = kill.cancelled() => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            let _ = exit_tx.send(status.map(|status| status.code().unwrap_or(1)).unwrap_or(1));
        });
    }

    Ok(RunningCommand {
        stdin: Some(Box::new(stdin)),
        stdout: Some(Box::new(stdout)),
        stderr: Some(Box::new(stderr)),
        control: CommandControl { master: None, kill },
        exit_status: exit_rx,
    })
}

fn command_builder(request: &ShellRequest, term: &str) -> CommandBuilder {
    let mut builder = CommandBuilder::new(&request.program);
    for arg in &request.args {
        builder.arg(arg);
    }
    builder.env("TERM", term);
    for (key, value) in &request.env {
        builder.env(key, value);
    }
    if let Some(cwd) = &request.cwd {
        builder.cwd(cwd);
    }
    builder
}

/// Resolves the shell to run for an interactive session.
///
/// `SHELL` wins so a user's configured shell is honoured, then the platform
/// default shell, then `/bin/sh` as the POSIX fallback. Android has no `SHELL`
/// variable and no guaranteed `bash`, so `/system/bin/sh` is checked explicitly.
pub fn resolve_default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.trim().is_empty()
    {
        return shell;
    }
    #[cfg(unix)]
    {
        for candidate in ["/bin/bash", "/usr/bin/bash", "/system/bin/sh", "/bin/sh"] {
            if std::path::Path::new(candidate).exists() {
                return candidate.to_owned();
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(comspec) = std::env::var("COMSPEC") {
            return comspec;
        }
    }
    "/bin/sh".to_owned()
}

/// Splits a non-PTY command line the way a POSIX shell would, honouring single
/// and double quotes so `ssh host "sh -c 'echo hi'"` behaves as expected.
pub fn split_command_line(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_content = false;

    for ch in command.chars() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                has_content = true;
            }
            None if ch.is_whitespace() => {
                if has_content || !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                    has_content = false;
                }
            }
            None => {
                current.push(ch);
                has_content = true;
            }
        }
    }
    if has_content || !current.is_empty() {
        args.push(current);
    }
    args
}

/// Adapts a blocking reader to `AsyncRead` through a bounded chunk channel.
///
/// Bounded so a fast producer cannot buffer the whole stream in memory; the
/// reader thread then applies backpressure to the terminal itself.
struct BlockingReader {
    rx: mpsc::Receiver<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    offset: usize,
    done: bool,
}

impl BlockingReader {
    fn spawn(mut reader: Box<dyn Read + Send>) -> Self {
        const CHUNK: usize = 32 * 1024;
        let (tx, rx) = mpsc::channel(2);
        std::thread::spawn(move || {
            let mut buffer = vec![0u8; CHUNK];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if tx.blocking_send(Ok(buffer[..read].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = tx.blocking_send(Err(error));
                        break;
                    }
                }
            }
        });
        Self {
            rx,
            chunk: Vec::new(),
            offset: 0,
            done: false,
        }
    }
}

impl AsyncRead for BlockingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.offset < self.chunk.len() {
                let remaining = &self.chunk[self.offset..];
                let take = remaining.len().min(buf.remaining());
                buf.put_slice(&remaining[..take]);
                self.offset += take;
                return Poll::Ready(Ok(()));
            }
            if self.done {
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(chunk))) => {
                    self.chunk = chunk;
                    self.offset = 0;
                }
                Poll::Ready(Some(Err(error))) => {
                    self.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(None) => {
                    self.done = true;
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}

/// Adapts a blocking writer to `AsyncWrite`.
///
/// The queue is unbounded on purpose: the SSH channel window already bounds how
/// much data can be in flight, and a bounded queue would need a reserve future
/// to stay correct. `ponytail: unbounded write queue, bounded in practice by the
/// SSH channel window; add a permit-based queue if a client can outrun the child
/// indefinitely.`
struct BlockingWriter {
    tx: std::sync::mpsc::Sender<Vec<u8>>,
}

impl BlockingWriter {
    fn spawn(mut writer: Box<dyn Write + Send>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for chunk in rx {
                if let Err(error) = writer.write_all(&chunk).and_then(|()| writer.flush()) {
                    tracing::debug!(%error, "pty write failed");
                    break;
                }
            }
            // Dropping the writer here is what sends EOF to the child.
        });
        Self { tx }
    }
}

impl AsyncWrite for BlockingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        // A closed receiver means the child's input is already gone; reporting
        // a broken pipe lets the caller stop early instead of spinning.
        if self.tx.send(buf.to_vec()).is_err() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "shell input is closed",
            )));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_split_honours_quotes() {
        assert_eq!(split_command_line("uname -a"), vec!["uname", "-a"]);
        assert_eq!(
            split_command_line("sh -c 'echo hello world'"),
            vec!["sh", "-c", "echo hello world"]
        );
        assert_eq!(
            split_command_line(r#"sh -c "printf '%s' a b""#),
            vec!["sh", "-c", "printf '%s' a b"]
        );
        assert_eq!(split_command_line("   "), Vec::<String>::new());
    }

    #[test]
    fn default_shell_is_never_empty() {
        assert!(!resolve_default_shell().is_empty());
    }

    // `-c` and this quoting are POSIX shell semantics; `cmd.exe` would wait on
    // stdin instead.
    #[cfg(unix)]
    #[tokio::test]
    async fn piped_command_reports_stdout_stderr_and_exit_status() {
        let request = ShellRequest {
            program: resolve_default_shell(),
            args: vec![
                "-c".to_owned(),
                "printf out; printf err 1>&2; exit 3".to_owned(),
            ],
            env: Vec::new(),
            cwd: None,
        };
        let mut command = spawn_with_pipes(&request, None).expect("spawn");

        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut stdout_reader = command.take_stdout().expect("stdout");
        let mut stderr_reader = command.take_stderr().expect("stderr");
        tokio::join!(
            tokio::io::AsyncReadExt::read_to_string(&mut stdout_reader, &mut stdout),
            tokio::io::AsyncReadExt::read_to_string(&mut stderr_reader, &mut stderr),
        );

        assert_eq!(stdout, "out");
        assert_eq!(stderr, "err");
        assert_eq!(command.wait_exit_status().await, 3);
    }

    #[tokio::test]
    async fn killed_command_reports_a_failure_status() {
        let request = ShellRequest {
            program: resolve_default_shell(),
            args: vec!["-c".to_owned(), "sleep 60".to_owned()],
            env: Vec::new(),
            cwd: None,
        };
        let mut command = spawn_with_pipes(&request, None).expect("spawn");
        command.control().kill();
        assert_ne!(command.wait_exit_status().await, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_command_produces_a_terminal_and_resizes() {
        let request = ShellRequest {
            program: resolve_default_shell(),
            args: vec!["-c".to_owned(), "test -t 1 && echo tty-ok".to_owned()],
            env: Vec::new(),
            cwd: None,
        };
        let mut command = spawn_with_pty(&request, "xterm", 24, 80).expect("spawn pty");
        command.control().resize(40, 100, 0, 0);

        let mut stdout = String::new();
        let mut reader = command.take_stdout().expect("stdout");
        tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut stdout)
            .await
            .expect("read pty");

        assert!(
            stdout.contains("tty-ok"),
            "unexpected pty output: {stdout:?}"
        );
        assert_eq!(command.wait_exit_status().await, 0);
    }
}
