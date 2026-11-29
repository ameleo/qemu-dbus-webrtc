// SPDX-License-Identifier: MPL-2.0

//! Where the server's logs go. Under systemd, its output goes to the journal, which hands it on
//! to syslog: each line then starts with its syslog priority (`<3>` for an error, `<4>` for a
//! warning...), which journald reads (`SyslogLevelPrefix=`, on by default), without colors, and
//! without a time of its own, journald stamping each line. The line keeps its fields
//! (`user=`, `vm=`...), so that a syslog server that receives only the message still has them.
//! Anywhere else, the usual lines, in color on a terminal.

use std::io::IsTerminal;

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::format::{self, FormatEvent, FormatFields, Writer};
use tracing_subscriber::registry::LookupSpan;

/// Install the server's logs: the level from `RUST_LOG`, `info` by default.
pub fn init() {
    let filter =
        || tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if to_journal() {
        tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_ansi(false)
            .event_format(Journal(
                format::format()
                    .without_time()
                    .with_level(false)
                    .with_ansi(false),
            ))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_ansi(std::io::stdout().is_terminal())
            .init();
    }
}

/// Whether the standard output goes to the journal: systemd says so in `JOURNAL_STREAM`, the
/// device and inode of the stream it connected, which must still be the output's
/// (systemd.exec(5)): a child whose output was redirected inherits the variable.
fn to_journal() -> bool {
    let Ok(stream) = std::env::var("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(stat) = rustix::fs::fstat(std::io::stdout()) else {
        return false;
    };
    stream == format!("{}:{}", stat.st_dev, stat.st_ino)
}

/// The syslog priority of a level (RFC 5424, 6.2.1).
fn priority(level: &Level) -> u8 {
    match *level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        Level::DEBUG | Level::TRACE => 7,
    }
}

/// The usual line, after its syslog priority and its level.
struct Journal(format::Format<format::Full, ()>);

impl<S, N> FormatEvent<S, N> for Journal
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        // The level unpadded, so that the message does not start with a space.
        let level = event.metadata().level();
        write!(writer, "<{}>{level} ", priority(level))?;
        self.0.format_event(ctx, writer, event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A warning in a span: its priority first, then the level, the span and the fields, without
    /// a time or a color.
    #[test]
    fn a_journal_line() {
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = written.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || Sink(sink.clone()))
            .event_format(Journal(
                format::format()
                    .without_time()
                    .with_level(false)
                    .with_ansi(false),
            ))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("vm", name = "win11");
            let _entered = span.enter();
            tracing::warn!(user = "alice", "wrong user or password");
        });
        let line = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(line.starts_with("<4>WARN vm{name=\"win11\"}:"), "{line}");
        assert!(
            line.contains("wrong user or password user=\"alice\""),
            "{line}"
        );
        assert!(!line.contains('\x1b'), "{line}");
    }

    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn priorities() {
        assert_eq!(priority(&Level::ERROR), 3);
        assert_eq!(priority(&Level::WARN), 4);
        assert_eq!(priority(&Level::INFO), 6);
        assert_eq!(priority(&Level::DEBUG), 7);
    }
}
