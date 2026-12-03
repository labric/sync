use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crash_handler::{CrashEventResult, CrashHandler};
use minidump::{Minidump, MinidumpModuleList, MinidumpSystemInfo, Module};
use minidump_unwind::symbols::debuginfo::DebugInfoSymbolProvider;
use minidumper::{Client, LoopAction, MinidumpBinary, Server, ServerHandler, SocketName};

mod image;

const MONITOR_ARG: &str = "--crash-monitor";
const SOCKET_PREFIX: &str = "ls-";
const SOCKET_RANDOM_BYTES: usize = 12;
// Leave startup usable if the monitor binary or local socket cannot start.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const CONNECT_RETRY: Duration = Duration::from_millis(10);
const MAX_FRAMES: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum CrashKind {
    Panic,
    Native,
}

type Save = fn(CrashKind, String, Vec<u64>);

pub(super) fn install(save: Save) {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(image) = image::Executable::current() {
            let frames = image.panic_frames();
            if !frames.is_empty() {
                save(CrashKind::Panic, image.id.to_string(), frames);
            }
        }
        previous_hook(info);
    }));

    // The crash handler must remain attached for the life of the application.
    if let Some(handler) = start_monitor() {
        std::mem::forget(handler);
    }
}

fn start_monitor() -> Option<CrashHandler> {
    let mut temporary = tempfile::Builder::new();
    temporary
        .prefix(SOCKET_PREFIX)
        .rand_bytes(SOCKET_RANDOM_BYTES);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = temporary.tempdir().ok()?;
    let socket = dir.path().join("s");
    let mut child = Command::new(std::env::current_exe().ok()?)
        .arg(MONITOR_ARG)
        .arg(dir.path().file_name()?)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let client = loop {
        if let Ok(client) = Client::with_name(SocketName::Path(&socket)) {
            break Some(client);
        }
        if Instant::now() >= deadline || !matches!(child.try_wait(), Ok(None)) {
            break None;
        }
        std::thread::sleep(CONNECT_RETRY);
    };

    if let (Some(client), Some(lifetime)) = (client, child.stdin.take()) {
        if let Ok(handler) = attach(client, lifetime) {
            #[cfg(target_os = "linux")]
            handler.set_ptracer(Some(child.id()));
            // The monitor owns cleanup once the connection is established.
            let _ = dir.keep();
            return Some(handler);
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    None
}

fn attach(client: Client, lifetime: ChildStdin) -> Result<CrashHandler, crash_handler::Error> {
    // SAFETY: Use the crash client's preconnected IPC with the original context.
    // No symbol lookup, report construction, or persistence runs on this thread.
    CrashHandler::attach(unsafe {
        crash_handler::make_crash_event(move |context: &crash_handler::CrashContext| {
            // Keep the helper's stdin open for the lifetime of this handler.
            let _keep_open = &lifetime;
            let _ = client.request_dump(context);
            CrashEventResult::Handled(false)
        })
    })
}

pub(super) fn run_monitor(save: Save, monitor_ready: impl FnOnce()) -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(MONITOR_ARG.as_ref()) {
        return false;
    }

    let Some(name) = args.next() else {
        return true;
    };
    let Some(name) = name.to_str() else {
        return true;
    };
    // The library removes the socket path before binding. Confine that action to
    // the private temporary directory created by the client.
    let valid_name = name.strip_prefix(SOCKET_PREFIX).is_some_and(|random| {
        random.len() == SOCKET_RANDOM_BYTES
            && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
    });
    if !valid_name {
        return true;
    }
    let dir = std::env::temp_dir().join(name);
    if !std::fs::symlink_metadata(&dir).is_ok_and(private_socket_directory) {
        return true;
    }
    let socket = dir.join("s");
    if let Ok(mut server) = Server::with_name(SocketName::Path(&socket)) {
        static PARENT_EXITED: AtomicBool = AtomicBool::new(false);
        // EOF also covers a parent that exits before connecting, and platforms
        // where a dead client's socket may otherwise take time to close.
        let watcher = std::thread::Builder::new().spawn(|| {
            let _ = std::io::stdin().read(&mut [0]);
            PARENT_EXITED.store(true, Ordering::Relaxed);
        });
        if watcher.is_ok() {
            monitor_ready();
            let (captured, dump) = mpsc::channel();
            let _ = server.run(Box::new(Monitor { captured }), &PARENT_EXITED, None);
            // Let the library acknowledge the dump before unwinding or saving it.
            if let Some((id, frames)) = dump.try_recv().ok().and_then(dump_frames) {
                save(CrashKind::Native, id, frames);
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
    true
}

fn private_socket_directory(metadata: std::fs::Metadata) -> bool {
    if !metadata.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or caller requirements.
        metadata.mode() & 0o077 == 0 && metadata.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(windows)]
    {
        true
    }
}

struct Monitor {
    captured: mpsc::Sender<MinidumpBinary>,
}

impl ServerHandler for Monitor {
    fn create_minidump_file(&self) -> io::Result<(File, PathBuf)> {
        // Unlinked on Unix and delete-on-close on Windows. The path is only
        // metadata for the library; it writes using the file handle.
        Ok((tempfile::tempfile()?, PathBuf::new()))
    }

    fn on_minidump_created(&self, result: Result<MinidumpBinary, minidumper::Error>) -> LoopAction {
        if let Ok(dump) = result {
            let _ = self.captured.send(dump);
        }
        LoopAction::Exit
    }

    fn on_message(&self, _kind: u32, _buffer: Vec<u8>) {}
}

fn dump_frames(mut binary: MinidumpBinary) -> Option<(String, Vec<u64>)> {
    let bytes = match binary.contents {
        Some(bytes) => bytes,
        None => {
            let mut bytes = Vec::new();
            binary.file.rewind().ok()?;
            binary.file.read_to_end(&mut bytes).ok()?;
            bytes
        }
    };
    let dump = Minidump::read(bytes).ok()?;
    let system: MinidumpSystemInfo = dump.get_stream().ok()?;
    let modules: MinidumpModuleList = dump.get_stream().ok()?;
    let main = modules.main_module()?;
    let id = main.debug_identifier()?;
    let executable = std::env::current_exe().ok()?;
    if id != image::read_debug_id(&executable)? {
        return None;
    }
    // macOS can omit the executable path from the dump while still recording its
    // UUID. Use our verified copy to read unwind information in that case.
    let mut executable_module = main.clone();
    executable_module.name = executable.to_str()?.to_owned();
    let unwind_modules = MinidumpModuleList::from_modules(
        std::iter::once(executable_module)
            .chain(modules.iter().skip(1).cloned())
            .collect(),
    );

    let frames = futures::executor::block_on(async {
        let symbols = DebugInfoSymbolProvider::builder()
            .build(&system, &unwind_modules)
            .await;
        let state = minidump_processor::process_minidump(&dump, &symbols)
            .await
            .ok()?;
        let crashed = state.threads.get(state.requesting_thread?)?;
        Some(
            crashed
                .frames
                .iter()
                .filter_map(|frame| {
                    let relative = frame.instruction.checked_sub(main.base_address())?;
                    (relative < main.size()).then_some(relative)
                })
                .take(MAX_FRAMES)
                .collect::<Vec<_>>(),
        )
    })?;
    (!frames.is_empty()).then(|| (id.to_string(), frames))
}

#[cfg(feature = "crash-smoke-test")]
pub(super) fn smoke_test() {
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("--crash-smoke-panic") => smoke_panic(),
        Some("--crash-smoke-native") => smoke_native(),
        _ => {}
    }
}

#[cfg(feature = "crash-smoke-test")]
#[inline(never)]
fn smoke_panic() -> ! {
    panic!("/Users/labric-smoke-private/pairing.json token=labric-smoke-private");
}

#[cfg(feature = "crash-smoke-test")]
#[inline(never)]
fn smoke_native() -> ! {
    // SAFETY: An illegal-instruction trap cannot return. The process uses the
    // same OS exception path as an actual native fault.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        std::arch::asm!("ud2", options(noreturn));
        #[cfg(target_arch = "aarch64")]
        std::arch::asm!(".long 0x00000000", options(noreturn));
    }
}
