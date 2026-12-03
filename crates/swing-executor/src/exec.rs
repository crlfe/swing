use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use swing_core::{ExecRequest, Frame, Kind, Response, StreamData};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::fs::SafeRoot;

const READ_CHUNK: usize = 64 * 1024;

pub async fn run(
    req: ExecRequest,
    root: &SafeRoot,
    tx: mpsc::Sender<Frame>,
    stream: u32,
) -> Result<i32> {
    if req.argv.is_empty() {
        bail!("empty argv");
    }

    let cwd = match req.cwd.as_deref() {
        Some(p) if !p.is_empty() => root.dir(p).await.map_err(|e| anyhow::anyhow!("{e}"))?,
        _ => root.root().to_path_buf(),
    };

    let mut cmd = Command::new(&req.argv[0]);
    cmd.args(&req.argv[1..])
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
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
        cmd.env("HOME", root.root());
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

    let code = match req.timeout_ms {
        Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), child.wait()).await {
            Ok(status) => status.context("waiting for child")?.code().unwrap_or(-1),
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                124
            }
        },
        None => child
            .wait()
            .await
            .context("waiting for child")?
            .code()
            .unwrap_or(-1),
    };

    if let Some(t) = out_task {
        let _ = t.await;
    }
    if let Some(t) = err_task {
        let _ = t.await;
    }

    tx.send(Frame::encode(
        stream,
        Kind::Resp,
        &Response::ExecExit { code },
    )?)
    .await
    .ok();

    Ok(code)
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
