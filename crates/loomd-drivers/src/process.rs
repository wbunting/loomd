use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use loomd_core::{CoreError, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc};

/// Spawned CLI child process with line-buffered writer channel and owned `Child` handle.
pub struct SpawnedProcess {
    pub child: Arc<Mutex<Child>>,
    pub stdin_tx: mpsc::UnboundedSender<String>,
    pub stdout: BufReader<ChildStdout>,
}

/// Spawn a subprocess with piped stdin/stdout/stderr, `kill_on_drop(true)`,
/// dedicated stdin writer task, and background stderr logger.
///
/// Conflicting `HERDR_*` pane variables are scrubbed from the child environment
/// before applying explicit provider `env` overrides so wrapped CLIs (`pi`,
/// `claude`, `codex`, `opencode`, …) never fight `loomd` for the same Herdr pane.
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

    loomd_core::herdr::scrub_herdr_env(&mut cmd);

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
pub async fn shutdown_child(child: &Arc<Mutex<Child>>) -> Result<()> {
    let mut guard = child.lock().await;
    if guard.try_wait()?.is_none() {
        guard.start_kill()?;
        tokio::time::timeout(std::time::Duration::from_secs(2), guard.wait())
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "provider did not exit after kill",
                )
            })??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn scrub_herdr_env_removes_herdr_pane_variables_from_child() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(
                r#"printf 'ENV=%s|SOCK=%s|PANE=%s|TAB=%s|WS=%s|SESS=%s|BIN=%s|KEEP=%s' \
                "$HERDR_ENV" "$HERDR_SOCKET_PATH" "$HERDR_PANE_ID" "$HERDR_TAB_ID" \
                "$HERDR_WORKSPACE_ID" "$HERDR_SESSION" "$HERDR_BIN_PATH" "$LOOMD_KEEP""#,
            )
            .env("HERDR_ENV", "1")
            .env("HERDR_SOCKET_PATH", "/tmp/herdr.sock")
            .env("HERDR_PANE_ID", "w1:p1")
            .env("HERDR_TAB_ID", "w1:t1")
            .env("HERDR_WORKSPACE_ID", "w1")
            .env("HERDR_SESSION", "default")
            .env("HERDR_BIN_PATH", "/usr/bin/herdr")
            .env("LOOMD_KEEP", "yes");

        loomd_core::herdr::scrub_herdr_env(&mut cmd);

        let output = cmd.output().await.expect("run sh");
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout, "ENV=|SOCK=|PANE=|TAB=|WS=|SESS=|BIN=|KEEP=yes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_line_process_allows_explicit_provider_env_after_scrub() {
        let mut env = BTreeMap::new();
        env.insert("LOOMD_EXPLICIT".to_owned(), "ok".to_owned());
        let mut spawned = spawn_line_process(
            "test",
            "sh",
            &[
                "-c".to_owned(),
                r#"echo "ENV=${HERDR_ENV:-unset} EXPLICIT=${LOOMD_EXPLICIT:-unset}""#.to_owned(),
            ],
            Path::new("/tmp"),
            &env,
        )
        .expect("spawn sh");

        let mut line = String::new();
        spawned
            .stdout
            .read_line(&mut line)
            .await
            .expect("read line");
        assert_eq!(line.trim(), "ENV=unset EXPLICIT=ok");
        shutdown_child(&spawned.child).await.unwrap();
    }
}
