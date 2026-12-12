//! Single-line UTC stdout logs. Syslog severity prefixes are consumed by
//! systemd's journal stream and remain visible in ordinary stdout captures.
use std::fmt;
use std::io;

use clap::ValueEnum;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::{
    format::{FormatEvent, FormatFields, Writer},
    time::{FormatTime, SystemTime},
    FmtContext,
};
use tracing_subscriber::registry::LookupSpan;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    fn filter(self) -> LevelFilter {
        match self {
            Self::Off => LevelFilter::OFF,
            Self::Error => LevelFilter::ERROR,
            Self::Warn => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
            Self::Trace => LevelFilter::TRACE,
        }
    }
}

fn priority(level: &Level) -> u8 {
    match *level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        Level::DEBUG | Level::TRACE => 7,
    }
}

struct LogFormat;

impl<S, N> FormatEvent<S, N> for LogFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        write!(writer, "<{}>", priority(meta.level()))?;
        SystemTime::default().format_time(&mut writer)?;
        write!(writer, " {} {}: ", meta.level(), meta.target())?;

        // Keep a single physical line even if an error or device name
        // contains a newline, terminal escape or other control character.
        let mut fields = String::new();
        ctx.field_format().format_fields(Writer::new(&mut fields), event)?;
        for ch in fields.chars() {
            if ch.is_control() {
                for escaped in ch.escape_default() {
                    write!(writer, "{escaped}")?;
                }
            } else {
                write!(writer, "{ch}")?;
            }
        }
        writeln!(writer)
    }
}

pub fn init(level: LogLevel) {
    // Explicit builder filter, not fmt::init(), which reads RUST_LOG.
    tracing_subscriber::fmt()
        .with_max_level(level.filter())
        .with_ansi(false)
        .with_writer(io::stdout)
        .event_format(LogFormat)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn output(level: LogLevel) -> String {
        let buffer = Capture::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level.filter())
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .event_format(LogFormat)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "test", "error");
            tracing::warn!(target: "test", "warn");
            tracing::info!(target: "test", "info\nnext\r\x1b");
            tracing::debug!(target: "test", "debug");
            tracing::trace!(target: "test", "trace");
        });
        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn format_and_priority() {
        let all = output(LogLevel::Trace);
        let lines: Vec<_> = all.lines().collect();
        assert_eq!(lines.len(), 5);
        for (line, prefix, name) in [
            (lines[0], "<3>", "ERROR"),
            (lines[1], "<4>", "WARN"),
            (lines[2], "<6>", "INFO"),
            (lines[3], "<7>", "DEBUG"),
            (lines[4], "<7>", "TRACE"),
        ] {
            assert!(line.starts_with(prefix), "{line}");
            let (timestamp, rest) = line[3..].split_once(' ').unwrap();
            assert!(timestamp.contains('T') && timestamp.ends_with('Z'));
            assert!(rest.starts_with(&format!("{name} test: ")));
        }
        assert!(lines[2].ends_with(r"info\nnext\r\x1b"), "{}", lines[2]);
        assert!(!all.contains('\x1b'));
    }

    #[test]
    fn severity_filter() {
        for (level, count) in [
            (LogLevel::Off, 0), (LogLevel::Error, 1),
            (LogLevel::Warn, 2), (LogLevel::Info, 3),
            (LogLevel::Debug, 4), (LogLevel::Trace, 5),
        ] {
            assert_eq!(output(level).lines().count(), count, "{level:?}");
        }
    }
}
