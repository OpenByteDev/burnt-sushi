use dll_syringe::process::{OwnedProcess, Process};
use fallible_iterator::FallibleIterator;
use log::{error, info};
use project_uninit::partial_init;
use std::{
    io,
    mem::{self, MaybeUninit},
    num::NonZeroU32,
    os::windows::prelude::{AsRawHandle, HandleOrInvalid, OwnedHandle},
    ptr,
    time::Duration,
};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_NO_MORE_FILES, FALSE, GetLastError, HWND, SetLastError, TRUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        UI::WindowsAndMessaging::{
            EnumChildWindows, EnumThreadWindows, GetClassNameW, GetWindowTextLengthW,
            GetWindowTextW, GetWindowThreadProcessId,
        },
    },
    core::BOOL,
};
use wineventhook::{AccessibleObjectId, EventFilter, WindowEventHook, WindowHandle, raw_event};

#[derive(Debug)]
pub struct SpotifyProcessScanner {
    notifier: tokio::sync::watch::Sender<SpotifyState>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub enum SpotifyState {
    Running(SpotifyInfo),
    Stopped,
}

impl SpotifyState {
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            SpotifyState::Running(info) => Ok(SpotifyState::Running(info.try_clone()?)),
            SpotifyState::Stopped => Ok(SpotifyState::Stopped),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct SpotifyInfo {
    pub process: OwnedProcess,
    pub main_window: WindowHandle,
}

unsafe impl Send for SpotifyInfo {}
unsafe impl Sync for SpotifyInfo {}

impl SpotifyInfo {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            process: self.process.try_clone()?,
            main_window: self.main_window,
        })
    }
}

impl SpotifyProcessScanner {
    pub fn new() -> (Self, tokio::sync::watch::Receiver<SpotifyState>) {
        let (tx, rx) = tokio::sync::watch::channel(SpotifyState::Stopped);
        let scanner = Self { notifier: tx };
        (scanner, rx)
    }

    #[allow(dead_code)]
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move { self.run().await })
    }

    pub async fn run(&self) {
        const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
        const MAX_RETRY_DELAY: Duration = Duration::from_mins(1);

        while !self.notifier.is_closed() {
            let new_state =
                retry_with_backoff(MIN_RETRY_DELAY, MAX_RETRY_DELAY, || self.listen()).await;
            self.change_state(new_state);
        }
    }

    async fn listen(&self) -> io::Result<SpotifyState> {
        let state = self.notifier.borrow().try_clone()?;
        let new_state = match state {
            SpotifyState::Stopped => self.listen_stopped().await?,
            SpotifyState::Running(info) => self.listen_running(info).await?,
        };
        new_state.ok_or_else(|| io::Error::other("window event hook stopped unexpectedly"))
    }

    fn find_spotify() -> io::Result<Option<SpotifyInfo>> {
        for process in OwnedProcess::all() {
            if !is_spotify_process(process.borrowed()) {
                continue;
            }

            let mut windows = list_process_windows(process.borrowed())?;
            while let Some(window) = windows.next()? {
                if is_main_spotify_window(window) {
                    drop(windows);
                    return Ok(Some(SpotifyInfo {
                        process,
                        main_window: window,
                    }));
                }
            }
        }
        Ok(None)
    }

    fn change_state(&self, new_state: SpotifyState) {
        let _ = self.notifier.send(new_state);
    }

    async fn listen_stopped(&self) -> io::Result<Option<SpotifyState>> {
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

        let event_hook = WindowEventHook::hook(
            EventFilter::default()
                .all_processes()
                .all_threads()
                .skip_own_thread(true)
                .skip_own_process(true)
                .event(raw_event::OBJECT_SHOW)
                .predicate(|event| {
                    event.child_id().is_none() && event.object_type() == AccessibleObjectId::Window
                }),
            event_tx,
        )
        .await?;

        // Spotify may already be running, either from before this app started
        // or because it started before the hook was installed.
        match Self::find_spotify() {
            Ok(Some(info)) => {
                event_hook.unhook().await?;
                return Ok(Some(SpotifyState::Running(info)));
            }
            Ok(None) => {}
            Err(e) => {
                event_hook.unhook().await?;
                return Err(e);
            }
        }

        while let Some(event) = event_rx.recv().await {
            // scoped to make future Send
            let state = {
                let Some(window) = event.window_handle() else {
                    continue;
                };
                let Ok(process) = get_window_process(window) else {
                    continue;
                };
                if !is_spotify_process(process.borrowed()) || !is_main_spotify_window(window) {
                    continue;
                }

                SpotifyState::Running(SpotifyInfo {
                    process,
                    main_window: window,
                })
            };

            event_hook.unhook().await?;
            return Ok(Some(state));
        }

        event_hook.unhook().await?;
        Ok(None)
    }

    async fn listen_running(&self, info: SpotifyInfo) -> io::Result<Option<SpotifyState>> {
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

        let Ok(thread_id) = get_window_thread_id(info.main_window) else {
            return Ok(Some(SpotifyState::Stopped));
        };
        let process_id = info.process.pid()?;
        let event_hook = WindowEventHook::hook(
            EventFilter::default()
                .thread(thread_id)
                .process(process_id)
                .skip_own_thread(true)
                .skip_own_process(true)
                .event(raw_event::OBJECT_DESTROY)
                .predicate(|event| {
                    event.child_id().is_none() && event.object_type() == AccessibleObjectId::Window
                }),
            event_tx,
        )
        .await?;

        // The window may have been destroyed before the hook was installed.
        if get_window_thread_id(info.main_window).ok() != Some(thread_id) {
            event_hook.unhook().await?;
            return Ok(Some(SpotifyState::Stopped));
        }

        let new_state = loop {
            if let Some(event) = event_rx.recv().await {
                assert_eq!(event.thread_id(), thread_id.get());
                if event.window_handle() != Some(info.main_window) {
                    continue;
                }

                break Some(SpotifyState::Stopped);
            } else {
                break None;
            }
        };

        event_hook.unhook().await?;
        Ok(new_state)
    }
}

async fn retry_with_backoff<T, Fut>(
    min_delay: Duration,
    max_delay: Duration,
    mut f: impl FnMut() -> Fut,
) -> T
where
    Fut: Future<Output = io::Result<T>>,
{
    let mut delay = min_delay;
    loop {
        match f().await {
            Ok(value) => return value,
            Err(e) => {
                error!("Operation failed, retrying in {delay:?}: {e:#}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(max_delay);
            }
        }
    }
}

fn get_window_title_length(window: WindowHandle) -> io::Result<usize> {
    unsafe { SetLastError(0) };
    let result = unsafe { GetWindowTextLengthW(window.as_ptr()) };
    if result == 0 && unsafe { GetLastError() } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

fn get_window_title(window: WindowHandle) -> io::Result<String> {
    let text_len = get_window_title_length(window)?;
    if text_len == 0 {
        return Ok(String::new());
    }

    let mut text = Vec::with_capacity(text_len + 1); // +1 for null terminator
    unsafe { SetLastError(0) };
    let result =
        unsafe { GetWindowTextW(window.as_ptr(), text.as_mut_ptr(), text.capacity() as i32) };
    if result == 0 && unsafe { GetLastError() } != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { text.set_len(result as usize) };
    Ok(String::from_utf16_lossy(&text))
}

fn get_window_process(window: WindowHandle) -> io::Result<OwnedProcess> {
    let process_id = get_window_process_id(window)?;
    OwnedProcess::from_pid(process_id.get())
}

fn get_window_thread_id(window: WindowHandle) -> io::Result<NonZeroU32> {
    let thread_id = unsafe { GetWindowThreadProcessId(window.as_ptr(), ptr::null_mut()) };
    NonZeroU32::new(thread_id).ok_or_else(io::Error::last_os_error)
}

fn get_window_process_id(window: WindowHandle) -> io::Result<NonZeroU32> {
    let mut process_id = 0;
    unsafe { GetWindowThreadProcessId(window.as_ptr(), &raw mut process_id) };
    NonZeroU32::new(process_id).ok_or_else(io::Error::last_os_error)
}

fn is_spotify_process(process: impl Process) -> bool {
    match process.base_name() {
        Ok(mut name) => {
            name.make_ascii_lowercase();
            name.to_string_lossy().contains("spotify")
        }
        Err(_) => false,
    }
}

fn is_main_spotify_window(window: WindowHandle) -> bool {
    let Ok(title) = get_window_title(window) else {
        return false;
    };

    if title.trim().is_empty() || title == "G" || title == "Default IME" {
        return false;
    }

    let Ok(class_name) = get_window_class_name(window) else {
        return false;
    };
    info!("Found window '{title}' of class '{class_name}'.");
    class_name.starts_with("Chrome_WidgetWin")
        || class_name == "Chrome_RenderWidgetHostHWND"
        || class_name == "GDI+ Hook Window Class"
}

fn get_window_class_name(window: WindowHandle) -> io::Result<String> {
    let mut class_name_buf = [const { MaybeUninit::uninit() }; 256];
    let result = unsafe {
        GetClassNameW(
            window.as_ptr(),
            class_name_buf[0].as_mut_ptr(),
            class_name_buf.len() as i32,
        )
    };
    match result {
        0 => Err(io::Error::last_os_error()),
        name_len => {
            let name_len = name_len as usize;
            let class_name = unsafe { class_name_buf[..name_len].assume_init_ref() };
            Ok(String::from_utf16_lossy(class_name))
        }
    }
}

fn list_threads() -> io::Result<impl FallibleIterator<Item = THREADENTRY32, Error = io::Error>> {
    Toolhelp32ThreadIterator::new()
}

fn list_process_threads(
    process: impl Process,
) -> io::Result<impl FallibleIterator<Item = u32, Error = io::Error>> {
    let process_id = process.pid()?.get();
    list_threads().map(move |iter| {
        iter.filter(move |thread| Ok(thread.th32OwnerProcessID == process_id))
            .map(|thread| Ok(thread.th32ThreadID))
    })
}

fn list_process_windows(
    process: impl Process,
) -> io::Result<impl FallibleIterator<Item = WindowHandle, Error = io::Error>> {
    list_process_threads(process).map(|iter| {
        iter.flat_map(|thread| {
            Ok(fallible_iterator::convert(
                list_thread_windows(thread, true).into_iter().map(Ok),
            ))
        })
    })
}

struct Toolhelp32ThreadIterator {
    snapshot: OwnedHandle,
    first: bool,
}

impl Toolhelp32ThreadIterator {
    pub fn new() -> io::Result<Self> {
        let snapshot = unsafe {
            CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0 /* ignored for SNAPTHREAD */)
        };
        let snapshot = unsafe { HandleOrInvalid::from_raw_handle(snapshot) };
        let snapshot: OwnedHandle = snapshot
            .try_into()
            .map_err(|_| io::Error::last_os_error())?;

        Ok(Toolhelp32ThreadIterator {
            snapshot,
            first: true,
        })
    }
}

impl FallibleIterator for Toolhelp32ThreadIterator {
    type Item = THREADENTRY32;
    type Error = io::Error;

    fn next(&mut self) -> io::Result<Option<Self::Item>> {
        let mut thread = MaybeUninit::<THREADENTRY32>::uninit();
        partial_init!(thread => {
            dwSize: mem::size_of::<THREADENTRY32>() as u32
        });

        let result = if self.first {
            self.first = false;
            unsafe { Thread32First(self.snapshot.as_raw_handle(), thread.as_mut_ptr()) }
        } else {
            unsafe { Thread32Next(self.snapshot.as_raw_handle(), thread.as_mut_ptr()) }
        };
        if result == FALSE {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) {
                return Ok(None);
            } else {
                return Err(err);
            }
        }

        let thread = unsafe { thread.assume_init() };
        Ok(Some(thread))
    }
}

fn list_thread_windows(thread_id: u32, include_children: bool) -> Vec<WindowHandle> {
    extern "system" fn enum_proc(window_handle: HWND, windows: isize) -> BOOL {
        let windows = unsafe { &mut *(windows as *mut Vec<WindowHandle>) };
        windows.push(unsafe { WindowHandle::new_unchecked(window_handle) });
        TRUE // continue
    }

    let mut windows = Vec::<WindowHandle>::new();
    let _result = unsafe {
        EnumThreadWindows(
            thread_id,
            Some(enum_proc),
            (&raw mut windows).expose_provenance().cast_signed(),
        )
    };

    if include_children {
        let root_window_count = windows.len();
        for i in 0..root_window_count {
            let window = windows[i];
            unsafe {
                EnumChildWindows(
                    window.as_ptr(),
                    Some(enum_proc),
                    (&raw mut windows).expose_provenance().cast_signed(),
                )
            };
        }
    }

    windows
}
