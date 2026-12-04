use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use swing_core::{ExecRequest, Frame, Kind, Response, StreamData, TerminalSize};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::fs::SafeRoot;

const READ_CHUNK: usize = 64 * 1024;
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;
const MAX_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

fn timeout_deadline(timeout_ms: Option<u64>) -> Option<Instant> {
    timeout_ms.map(|ms| {
        let ms = ms.min(MAX_TIMEOUT_MS);
        Instant::now() + Duration::from_millis(ms)
    })
}

pub enum Input {
    Stdin(Vec<u8>),
    Resize(TerminalSize),
    Reset,
}

pub async fn run(
    req: ExecRequest,
    root: &SafeRoot,
    tx: mpsc::Sender<Frame>,
    stream: u32,
    input: mpsc::Receiver<Input>,
) -> Result<i32> {
    if req.argv.is_empty() {
        bail!("empty argv");
    }

    let cwd = match req.cwd.as_deref() {
        Some(p) if !p.is_empty() => Some(root.dir_fd(p).map_err(|e| anyhow::anyhow!("{e}"))?),
        _ => Some(root.dir_fd("").map_err(|e| anyhow::anyhow!("{e}"))?),
    };

    let home = root.root().to_path_buf();
    if req.pty {
        run_pty(req, cwd, home, tx, stream, input).await
    } else {
        run_piped(req, cwd, home, tx, stream, input).await
    }
}

fn prepare(req: &ExecRequest, cwd: Option<OwnedFd>, home: &Path, pty: bool) -> Command {
    let mut cmd = Command::new(&req.argv[0]);
    cmd.args(&req.argv[1..])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(if pty { Stdio::null() } else { Stdio::piped() })
        .stderr(if pty { Stdio::null() } else { Stdio::piped() })
        .kill_on_drop(true);

    // Enter the working directory by descriptor so a concurrent rename or
    // symlink swap cannot redirect the child outside the workspace.
    if let Some(cwd) = cwd {
        unsafe {
            cmd.pre_exec(move || {
                if libc::fchdir(cwd.as_raw_fd()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    // Inherit the container's curated environment (set by bwrap), then apply
    // per-request overrides.
    for key in [
        "PATH",
        "HOME",
        "USER",
        "TERM",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "NIX_CONFIG",
        "NIX_SSL_CERT_FILE",
        "SSL_CERT_FILE",
    ] {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    if std::env::var_os("PATH").is_none() {
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    if std::env::var_os("HOME").is_none() {
        cmd.env("HOME", home);
    }
    cmd.env(
        "TERM",
        std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into()),
    );
    cmd.env(
        "LANG",
        std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
    );
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    cmd
}

async fn run_piped(
    req: ExecRequest,
    cwd: Option<OwnedFd>,
    home: PathBuf,
    tx: mpsc::Sender<Frame>,
    stream: u32,
    mut input: mpsc::Receiver<Input>,
) -> Result<i32> {
    let mut cmd = prepare(&req, cwd, &home, false);
    let mut child = cmd.spawn().context("spawning command")?;
    let pid = child.id().unwrap_or(0);
    tx.send(Frame::encode(
        stream,
        Kind::Resp,
        &Response::ExecStarted { pid },
    )?)
    .await
    .ok();

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let out_task = stdout.map(|out| {
        let tx = tx.clone();
        tokio::spawn(pump(out, tx, stream, true))
    });
    let err_task = stderr.map(|err| {
        let tx = tx.clone();
        tokio::spawn(pump(err, tx, stream, false))
    });

    let code = piped_loop(&mut child, &mut input, req.timeout_ms).await?;

    if let Some(t) = out_task {
        let _ = t.await;
    }
    if let Some(t) = err_task {
        let _ = t.await;
    }

    send_exit(&tx, stream, code).await;
    Ok(code)
}

async fn run_pty(
    req: ExecRequest,
    cwd: Option<OwnedFd>,
    home: PathBuf,
    tx: mpsc::Sender<Frame>,
    stream: u32,
    mut input: mpsc::Receiver<Input>,
) -> Result<i32> {
    let size = req.size.unwrap_or(TerminalSize {
        rows: DEFAULT_ROWS,
        cols: DEFAULT_COLS,
    });
    let (master, slave) = open_pty(size)?;
    let master_fd = master.as_raw_fd();
    let slave_fd = slave.as_raw_fd();

    let mut cmd = prepare(&req, cwd, &home, true);
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            for fd in 0..3 {
                if libc::dup2(slave_fd, fd) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            if slave_fd > 2 {
                libc::close(slave_fd);
            }
            if master_fd > 2 {
                libc::close(master_fd);
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("spawning pty command")?;
    drop(slave);
    let pid = child.id().unwrap_or(0);
    tx.send(Frame::encode(
        stream,
        Kind::Resp,
        &Response::ExecStarted { pid },
    )?)
    .await
    .ok();

    let master = Arc::new(master);
    let mut read_task = {
        let master = master.clone();
        let tx = tx.clone();
        tokio::spawn(async move { pty_pump(master, tx, stream).await })
    };

    let deadline = timeout_deadline(req.timeout_ms);
    let code = pty_loop(&mut child, &master, &mut input, deadline).await;

    if tokio::time::timeout(Duration::from_millis(500), &mut read_task)
        .await
        .is_err()
    {
        read_task.abort();
    }

    send_exit(&tx, stream, code).await;
    Ok(code)
}

async fn piped_loop(
    child: &mut Child,
    input: &mut mpsc::Receiver<Input>,
    timeout_ms: Option<u64>,
) -> Result<i32> {
    let deadline = timeout_deadline(timeout_ms);
    let timeout = async {
        match deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            status = child.wait() => {
                return Ok(status.context("waiting for child")?.code().unwrap_or(-1));
            }
            msg = input.recv() => {
                if matches!(msg, Some(Input::Reset)) {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Ok(130);
                }
            }
            _ = &mut timeout => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Ok(124);
            }
        }
    }
}

async fn pty_loop(
    child: &mut Child,
    master: &AsyncFd<OwnedFd>,
    input: &mut mpsc::Receiver<Input>,
    deadline: Option<Instant>,
) -> i32 {
    let timeout = async {
        match deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            status = child.wait() => {
                return status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
            }
            msg = input.recv() => {
                match msg {
                    Some(Input::Stdin(data)) => {
                        let _ = pty_write(master, &data).await;
                    }
                    Some(Input::Resize(size)) => resize(master.as_raw_fd(), size),
                    Some(Input::Reset) => {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        return 130;
                    }
                    None => {}
                }
            }
            _ = &mut timeout => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return 124;
            }
        }
    }
}

fn open_pty(size: TerminalSize) -> Result<(AsyncFd<OwnedFd>, OwnedFd)> {
    let mut master = -1;
    let mut slave = -1;
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &winsize,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error()).context("opening pseudo-terminal");
    }

    unsafe {
        let flags = libc::fcntl(master, libc::F_GETFL);
        if flags == -1 || libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
            let err = io::Error::last_os_error();
            libc::close(master);
            libc::close(slave);
            return Err(err).context("setting the pty nonblocking");
        }
        if libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
            let err = io::Error::last_os_error();
            libc::close(master);
            libc::close(slave);
            return Err(err).context("setting CLOEXEC on the pty master");
        }
    }

    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    // The OwnedFd is moved into AsyncFd and closed only when AsyncFd drops.
    let master = unsafe { AsyncFd::register(master) }.context("registering the pty master")?;
    Ok((master, slave))
}

fn resize(fd: std::os::fd::RawFd, size: TerminalSize) {
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &winsize);
    }
}

async fn pty_read(fd: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut guard = fd.readable().await?;
        match guard.try_io(|inner| {
            let n = unsafe {
                libc::read(
                    inner.get_ref().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(n)) => return Ok(n),
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        }
    }
}

async fn pty_write(fd: &AsyncFd<OwnedFd>, data: &[u8]) -> io::Result<()> {
    let mut remaining = data;
    while !remaining.is_empty() {
        let mut guard = fd.writable().await?;
        match guard.try_io(|inner| {
            let n = unsafe {
                libc::write(
                    inner.get_ref().as_raw_fd(),
                    remaining.as_ptr().cast(),
                    remaining.len(),
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(Ok(n)) => remaining = &remaining[n..],
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        }
    }
    Ok(())
}

async fn pty_pump(master: Arc<AsyncFd<OwnedFd>>, tx: mpsc::Sender<Frame>, stream: u32) {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = match pty_read(&master, &mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
            Err(_) => break,
        };
        let data = StreamData::Stdout(buf[..n].to_vec());
        let frame = match Frame::encode(stream, Kind::Data, &data) {
            Ok(f) => f,
            Err(_) => break,
        };
        if tx.send(frame).await.is_err() {
            break;
        }
    }
}

async fn send_exit(tx: &mpsc::Sender<Frame>, stream: u32, code: i32) {
    if let Ok(frame) = Frame::encode(stream, Kind::Resp, &Response::ExecExit { code }) {
        let _ = tx.send(frame).await;
    }
}

async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    tx: mpsc::Sender<Frame>,
    stream: u32,
    stdout: bool,
) {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let data = if stdout {
                    StreamData::Stdout(buf[..n].to_vec())
                } else {
                    StreamData::Stderr(buf[..n].to_vec())
                };
                let frame = match Frame::encode(stream, Kind::Data, &data) {
                    Ok(f) => f,
                    Err(_) => break,
                };
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_execution_deadlines() {
        assert!(timeout_deadline(None).is_none());
        assert!(timeout_deadline(Some(0)).is_some());
        // A caller-supplied u64::MAX used to overflow Instant arithmetic.
        assert!(timeout_deadline(Some(u64::MAX)).is_some());
    }
}
