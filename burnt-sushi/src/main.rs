#![warn(unsafe_op_in_unsafe_fn, clippy::pedantic)]
#![allow(
    non_snake_case,
    clippy::module_inception,
    clippy::ignored_unit_patterns,
    clippy::cast_possible_truncation,
    clippy::collapsible_if,
    clippy::redundant_else,
    clippy::needless_pass_by_value,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::redundant_closure_for_method_calls,
    clippy::cast_ptr_alignment,
    clippy::similar_names
)]
#![windows_subsystem = "windows"]

use anyhow::Context;
use dll_syringe::process::{OwnedProcess, Process};
use log::{debug, error, info, trace, warn};
use windows_sys::Win32::{
    Foundation::FALSE,
    System::Threading::{OpenProcess, PROCESS_TERMINATE, WaitForSingleObject},
};

use std::{
    env, io, num::NonZero, os::windows::prelude::FromRawHandle, path::PathBuf, sync::LazyLock,
    time::Duration,
};

use crate::{
    args::{ARGS, LogLevel},
    blocker::SpotifyAdBlocker,
    console::Console,
    logger::FileLog,
    named_mutex::NamedMutex,
};

mod args;
mod blocker;
mod console;
mod logger;
mod message_loop;
mod named_mutex;
mod provisioning;
mod resolver;
mod rpc;
mod spotify_process_scanner;
mod toast;
mod tray;

const APP_NAME: &str = "BurntSushi";
const APP_AUTHOR: &str = "OpenByte";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_NAME_WITH_VERSION: &str = concat!("BurntSushi v", env!("CARGO_PKG_VERSION"));
const DEFAULT_BLOCKER_FILE_NAME: &str = "BurntSushiBlocker_x64.dll";
const DEFAULT_FILTER_FILE_NAME: &str = "filter.toml";
const AUTOSTART_UPDATE_CHECK_DELAY: Duration = Duration::from_mins(30);

#[tokio::main(flavor = "current_thread")]
async fn main() {
    logger::global::init();

    log::set_max_level(ARGS.log_level.into_level_filter());

    if !ARGS.no_attach {
        if let Some(console) = Console::attach() {
            logger::global::get().console.attach(console);
            debug!("Attached to console");
        }
    }

    if ARGS.console {
        if let Some(console) = Console::alloc() {
            logger::global::get().console.attach(console);
            debug!("Allocated new console");
        }
    }

    configure_log_file(ARGS.log_file.clone());
    install_panic_hook();

    info!("{APP_NAME_WITH_VERSION}");
    trace!(
        "Running from {}",
        env::current_exe()
            .unwrap_or_else(|_| "<unknown>".into())
            .display()
    );
    trace!("Running with {:#?}", LazyLock::get(&ARGS).unwrap());

    for arg in args::IGNORED_ARGS.get().into_iter().flatten() {
        warn!("Ignoring unknown argument: {arg}");
    }

    if ARGS.install {
        match provisioning::install().await {
            Ok(()) => info!("App successfully installed."),
            Err(e) => error!("Failed to install application: {e:#}"),
        }
        return;
    }

    if ARGS.force_restart {
        match terminate_other_instances() {
            Ok(_) => debug!("Killed previously running instances"),
            Err(err) => {
                error!("Failed to open previously running instance (err={err})");
                return;
            }
        }
    }

    if ARGS.ignore_singleton {
        run_singleton().await;
    } else {
        let lock = NamedMutex::new(&format!("{APP_NAME} SINGLETON MUTEX")).unwrap();

        let mut guard_result = lock.try_lock();

        if ARGS.singleton_wait_for_shutdown {
            while matches!(guard_result, Ok(None)) {
                tokio::time::sleep(Duration::from_millis(100)).await;
                guard_result = lock.try_lock();
            }
        }

        match guard_result {
            Ok(Some(_guard)) => run_singleton().await,
            Ok(None) => {
                error!("App is already running. (use --ignore-singleton to ignore)\nExiting...");
            }
            Err(e) => {
                error!(
                    "Failed to lock singleton mutex: {e:#} (use --ignore-singleton to ignore)  "
                );
            }
        }
    }

    logger::global::unset();
}

fn configure_log_file(mut path: Option<PathBuf>) {
    if path.is_none() && ARGS.log_level == LogLevel::Debug {
        let mut auto_log_file = dirs::data_local_dir();
        if let Some(ref mut log_file) = auto_log_file {
            log_file.push("OpenByte");
            log_file.push("BurntSushi");
            log_file.push("BurntSushi.log");
        }
        path = auto_log_file;
    }
    if let Some(log_file) = path {
        logger::global::get().file = Some(FileLog::new(log_file));
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        logger::global::log_panic(&format!("thread '{name}' {info}"));
        default_hook(info);
    }));
}

async fn run_singleton() {
    if let Some(old_bin_path) = &ARGS.update_old_bin {
        info!("Removing old executable at {}.", old_bin_path.display());
        if let Err(e) = tokio::fs::remove_file(old_bin_path).await {
            warn!("Failed to remove old executable: {e:#}");
        }
    }

    run_app().await;
}

async fn run_app() {
    let (tray_exit_tx, tray_exit_rx) = tokio::sync::oneshot::channel();
    let system_tray = tray::Tray::spawn(tray_exit_tx).await.unwrap();

    let mut app = SpotifyAdBlocker::new();

    let (update_restart_tx, update_restart_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn(async move {
        if ARGS.autostart {
            tokio::time::sleep(AUTOSTART_UPDATE_CHECK_DELAY).await;
        }

        match provisioning::update().await {
            Ok(true) => update_restart_tx.send(()).unwrap(),
            Ok(false) => {}
            Err(e) => error!("App update failed: {e:#}"),
        }
    });

    tokio::select! {
        _ = app.run() => {
        }
        _ = wait_for_ctrl_c() => {
            debug!("Ctrl-C received");
        }
        Ok(()) = tray_exit_rx => {
            debug!("Exit requested from system tray");
        }
        Ok(_) = update_restart_rx => {
            debug!("Shutting down due to update");
        }
    }

    info!("Shutting down...");

    app.stop().await;
    system_tray.exit().await;

    info!("Exiting...");
}

async fn wait_for_ctrl_c() -> Result<(), ctrlc::Error> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut handler = Some(move || tx.send(()).unwrap());
    ctrlc::set_handler(move || {
        if let Some(h) = handler.take() {
            h();
        }
    })?;
    rx.await.unwrap();
    Ok(())
}

fn terminate_other_instances() -> anyhow::Result<()> {
    let other_processes = OwnedProcess::find_all_by_name(APP_NAME)
        .into_iter()
        .filter(|p| !p.is_current());

    for process in other_processes {
        let handle = unsafe {
            OpenProcess(
                PROCESS_TERMINATE,
                FALSE,
                process.pid().map_or(0, NonZero::get),
            )
        };

        if handle.is_null() {
            Err(io::Error::last_os_error()).context("Failed to access other running instances")?;
        }

        let process = unsafe { OwnedProcess::from_raw_handle(handle) };
        process.kill().context("Failed to kill process.")?;

        let _ = unsafe { WaitForSingleObject(handle, Duration::from_secs(5).as_millis() as _) };
    }

    Ok(())
}
