// SPDX-License-Identifier: MPL-2.0

//! The host's GPU metrics, from `qdw-gpu-metrics`: an optional service of its own, which holds
//! the capability they take (`CAP_PERFMON`). It writes them on each connection to its socket.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tracing::{info, warn};

/// The service's socket (packaging/gpu-metrics/qdw-gpu-metrics.socket).
const SOCKET: &str = "/run/qdw-gpu-metrics.sock";
/// How long the service has to answer: the first connection starts it.
const TIME: Duration = Duration::from_secs(2);
/// The most it may say: some 2 KiB for a GPU.
const MAX_BYTES: u64 = 256 * 1024;
/// The end of an OpenMetrics text.
const END: &str = "# EOF\n";

/// The GPUs' metrics: `None` without the service. One that fails is told once, until it
/// answers again.
pub async fn read() -> Option<String> {
    static FAILING: AtomicBool = AtomicBool::new(false);
    match read_from(Path::new(SOCKET)).await {
        Ok(text) => {
            if FAILING.swap(false, Ordering::Relaxed) {
                info!("the GPU metrics are back");
            }
            text
        }
        Err(e) => {
            if !FAILING.swap(true, Ordering::Relaxed) {
                warn!(error = format!("{e:#}"), "no GPU metrics");
            }
            None
        }
    }
}

async fn read_from(socket: &Path) -> Result<Option<String>> {
    let answer = async {
        let stream = match UnixStream::connect(socket).await {
            Ok(stream) => stream,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("connecting to {}", socket.display())),
        };
        let mut text = String::new();
        let mut limited = stream.take(MAX_BYTES + 1);
        let read = limited.read_to_string(&mut text).await;
        read.context("reading the GPU metrics")?;
        if text.len() as u64 > MAX_BYTES {
            bail!("more than {MAX_BYTES} bytes of GPU metrics");
        }
        check(&text)?;
        Ok(Some(text))
    };
    tokio::time::timeout(TIME, answer)
        .await
        .context("the GPU metrics did not come in time")?
}

/// That `text` may be put with the server's: whole, and of `qdw_gpu_` metrics only. A metric
/// defined twice, or a second end, would have the whole text refused.
fn check(text: &str) -> Result<()> {
    let Some(lines) = text.strip_suffix(END) else {
        bail!("GPU metrics without their end");
    };
    for line in lines.lines() {
        let name = ["# TYPE ", "# HELP ", "# UNIT "]
            .iter()
            .find_map(|descriptor| line.strip_prefix(descriptor))
            .unwrap_or(line);
        if !name.starts_with("qdw_gpu_") {
            bail!("not a GPU metric: {line:.80}");
        }
    }
    Ok(())
}

/// The `server`'s metrics and the `gpus`', in one text.
pub fn join(mut server: String, gpus: Option<String>) -> String {
    if let Some(gpus) = gpus {
        server.truncate(server.len() - END.len());
        server.push_str(&gpus);
    }
    server
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    use super::*;

    const GPU: &str = "# HELP qdw_gpu_fan_rpm Speed.\n# TYPE qdw_gpu_fan_rpm gauge\n\
        qdw_gpu_fan_rpm{gpu=\"0000:03:00.0\",sensor=\"fan1\"} 817.0\n# EOF\n";

    /// A service that answers one connection with `text`, then closes, or never does.
    fn service(name: &str, text: String, closes: bool) -> PathBuf {
        let socket =
            std::env::temp_dir().join(format!("qdw-gpu-metrics-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let _ = client.write_all(text.as_bytes()).await;
            if !closes {
                std::future::pending::<()>().await;
            }
        });
        socket
    }

    #[tokio::test]
    async fn the_service_s_metrics() {
        let socket = service("answers", GPU.into(), true);
        let gpus = read_from(&socket).await.unwrap();
        assert_eq!(gpus.as_deref(), Some(GPU));
        std::fs::remove_file(socket).unwrap();
        let server = "# TYPE qdw_vms_attached gauge\nqdw_vms_attached 0\n# EOF\n";
        let text = join(server.into(), gpus);
        assert_eq!(text.matches("# EOF").count(), 1);
        assert!(text.starts_with("# TYPE qdw_vms_attached gauge\nqdw_vms_attached 0\n# HELP"));
        assert!(text.ends_with("817.0\n# EOF\n"));
        assert_eq!(join(server.into(), None), server);
    }

    /// The service is optional: without its socket, no metric and no error.
    #[tokio::test]
    async fn without_the_service() {
        let none = Path::new("/nonexistent/qdw-gpu-metrics.sock");
        assert_eq!(read_from(none).await.unwrap(), None);
    }

    /// An answer that would spoil the server's text, that never ends or that is too long leaves
    /// the server's metrics alone.
    #[tokio::test]
    async fn an_answer_refused() {
        let long = format!("{}{END}", "qdw_gpu_a 1\n".repeat(30_000));
        for (name, text, closes) in [
            ("empty", String::new(), true),
            ("cut", GPU.replace(END, ""), true),
            ("other", format!("qdw_vms_attached 9\n{END}"), true),
            ("two-ends", format!("{GPU}{END}"), true),
            ("long", long, true),
            ("stuck", GPU.into(), false),
        ] {
            let socket = service(name, text, closes);
            assert!(read_from(&socket).await.is_err(), "{name}");
            std::fs::remove_file(socket).unwrap();
        }
    }
}
