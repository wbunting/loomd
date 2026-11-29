use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc};
use uagent_core::{CoreError, Result};

/// Spawned CLI child process with line-buffered writer channel and owned `Child` handle.
pub struct SpawnedProcess {
    pub child: Arc<Mutex<Child>>,
    pub stdin_tx: mpsc::UnboundedSender<String>,
    pub stdout: BufReader<ChildStdout>,
}

/// Spawn a subprocess with piped stdin/stdout/stderr, `kill_on_drop(true)`,
/// dedicated stdin writer task, and background stderr logger.
pub fn spawn_line_process(
    provider_name: &str,
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Result<SpawnedProcess> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    for (k, v) in env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| CoreError::SpawnFailed {
        command: format!("{program} {}", args.join(" ")),
        source,
    })?;

    let mut stdin = child.stdin.take().ok_or_else(|| CoreError::Protocol {
        provider: provider_name.to_owned(),
        message: "failed to capture child stdin".to_owned(),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| CoreError::Protocol {
        provider: provider_name.to_owned(),
        message: "failed to capture child stdout".to_owned(),
    })?;
    let stderr = child.stderr.take();

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    let writer_provider = provider_name.to_owned();
    tokio::spawn(async move {
        while let Some(mut line) = stdin_rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if let Err(err) = stdin.write_all(line.as_bytes()).await {
                tracing::debug!(provider = %writer_provider, %err, "child stdin write failed");
                break;
            }
            if let Err(err) = stdin.flush().await {
                tracing::debug!(provider = %writer_provider, %err, "child stdin flush failed");
                break;
            }
        }
    });

    if let Some(stderr) = stderr {
        let log_provider = provider_name.to_owned();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    tracing::debug!(provider = %log_provider, stderr = %trimmed, "provider stderr");
                }
            }
        });
    }

    Ok(SpawnedProcess {
        child: Arc::new(Mutex::new(child)),
        stdin_tx,
        stdout: BufReader::new(stdout),
    })
}

/// Gracefully terminate a spawned child process.
pub async fn shutdown_child(child: &Arc<Mutex<Child>>) {
    let mut guard = child.lock().await;
    let _ = guard.start_kill();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), guard.wait()).await;
}
