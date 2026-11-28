use std::{
    fmt::{Debug, Display},
    sync::{Mutex, MutexGuard, TryLockError},
};

use chrono::Local;

use log::Log;

use crate::APP_NAME;

use super::{ConsoleLog, FileLog, SimpleLog};

static LOGGER: GlobalLoggerHolder = GlobalLoggerHolder(Mutex::new(GlobalLogger::new()));

pub fn init() -> &'static GlobalLoggerHolder {
    let _ = log::set_logger(&LOGGER);
    &LOGGER
}

pub fn get() -> MutexGuard<'static, GlobalLogger> {
    LOGGER.0.lock().unwrap()
}

pub fn unset() {
    let mut logger = get();
    logger.console = ConsoleLog::new();
    logger.file = None;
}

/// Logs from a panic hook without blocking or panicking on the logger lock.
pub fn log_panic(message: &str) {
    match LOGGER.0.try_lock() {
        Ok(mut logger) => logger.write(log::Level::Error, message),
        Err(TryLockError::Poisoned(e)) => e.into_inner().write(log::Level::Error, message),
        Err(TryLockError::WouldBlock) => fallback_log!("{message}"),
    }
}

#[derive(Debug)]
pub struct GlobalLoggerHolder(Mutex<GlobalLogger>);

#[derive(Debug)]
pub struct GlobalLogger {
    pub console: ConsoleLog,
    pub file: Option<FileLog>,
}

impl GlobalLogger {
    pub const fn new() -> Self {
        GlobalLogger {
            console: ConsoleLog::new(),
            file: None,
        }
    }

    pub fn has_console(&self) -> bool {
        self.console.is_active()
    }

    #[allow(dead_code)]
    pub fn has_log_file(&self) -> bool {
        self.file.is_some()
    }

    fn write(&mut self, level: log::Level, args: impl Display) {
        let message = format!("[{level}] {args}");
        if let Err(e) = self.console.log(&message) {
            fallback_log!("Failed to write to console ({e:#}): {message}");
        }
        if let Some(file) = &mut self.file {
            let date_time = Local::now().format("%Y-%m-%d %H:%M:%S");
            let message = format!("{date_time} [{level}] {args}");
            if let Err(e) = file.log(&message) {
                fallback_log!("Failed to write to log file ({e:#}): {message}");
            }
        }
    }
}

impl Log for GlobalLoggerHolder {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        if !record.target().starts_with(APP_NAME) {
            return;
        }

        let mut logger = self.0.lock().unwrap();
        logger.write(record.level(), record.args());
    }

    fn flush(&self) {}
}
