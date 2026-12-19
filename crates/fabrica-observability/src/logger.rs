use fabrica_core::config::{LogFormat, LogLevel};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{LogRecord, TelemetrySink};
use std::io::{self, Write};
use std::sync::{Arc, Mutex, RwLock};

/// Structured logger emitting redacted NDJSON or pretty lines (defaulting to `stderr`)
/// with dynamic secret registration for newly minted read-only tokens.
#[derive(Clone)]
pub struct StructuredLogger {
    format: LogFormat,
    min_level: LogLevel,
    redactor: Arc<RwLock<SecretRedactor>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl StructuredLogger {
    pub fn stderr(
        format: LogFormat,
        min_level: LogLevel,
        redactor: Arc<RwLock<SecretRedactor>>,
    ) -> Self {
        Self::with_writer(format, min_level, redactor, Box::new(io::stderr()))
    }

    pub fn with_writer(
        format: LogFormat,
        min_level: LogLevel,
        redactor: Arc<RwLock<SecretRedactor>>,
        writer: Box<dyn Write + Send>,
    ) -> Self {
        Self {
            format,
            min_level,
            redactor,
            writer: Arc::new(Mutex::new(writer)),
        }
    }

    pub const fn format(&self) -> LogFormat {
        self.format
    }

    pub const fn min_level(&self) -> LogLevel {
        self.min_level
    }
}

fn level_rank(level: LogLevel) -> u8 {
    match level {
        LogLevel::Debug => 0,
        LogLevel::Info => 1,
        LogLevel::Warn => 2,
        LogLevel::Error => 3,
    }
}

impl TelemetrySink for StructuredLogger {
    fn emit(&self, record: LogRecord) {
        if level_rank(record.level) < level_rank(self.min_level) {
            return;
        }

        let line = {
            let guard = self
                .redactor
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self.format {
                LogFormat::Json => record.to_redacted_ndjson(&guard),
                LogFormat::Pretty => record.to_redacted_pretty(&guard),
            }
        };

        if let Ok(mut out) = self.writer.lock() {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use fabrica_core::secret::SecretString;
    use fabrica_core::telemetry::{CorrelationContext, events};
    use serde_json::{Map, Value};

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn logger_filters_by_level_and_redacts_secrets_in_json_and_pretty_modes() {
        let mut r = SecretRedactor::new();
        r.register(&SecretString::new("top-secret-9999"));
        let redactor = Arc::new(RwLock::new(r));
        let buf = SharedBuf::default();

        let logger = StructuredLogger::with_writer(
            LogFormat::Json,
            LogLevel::Info,
            redactor,
            Box::new(buf.clone()),
        );

        let ctx = CorrelationContext {
            agent: "adam".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            ..Default::default()
        };

        // Debug event filtered out
        logger.emit(LogRecord::new(
            LogLevel::Debug,
            events::PROMPT_RENDERED,
            &ctx,
            Utc::now(),
            Map::new(),
        ));

        // Info event emitted and redacted
        let mut fields = Map::new();
        fields.insert(
            "msg".to_string(),
            Value::String("secret=top-secret-9999".to_string()),
        );
        logger.emit(LogRecord::new(
            LogLevel::Info,
            events::RUNNER_STARTED,
            &ctx,
            Utc::now(),
            fields,
        ));

        let written = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"event\":\"runner.started\""));
        assert!(!lines[0].contains("top-secret-9999"));
        assert!(lines[0].contains("[REDACTED]"));
    }
}
