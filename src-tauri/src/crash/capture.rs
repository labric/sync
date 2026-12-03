// Limit report size and symbol lookup work, including unresolved frames.
const MAX_FRAMES: usize = 32;
const MAX_STACK_DEPTH: usize = 128;
const MAX_NAME_BYTES: usize = 250;
const MAX_SOURCE_NAME_BYTES: usize = 64;

pub(super) fn install(save: fn(Vec<String>, Option<String>)) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let source = info.location().and_then(|location| {
            let name = location.file().rsplit(['/', '\\']).next()?;
            if name.len() > MAX_SOURCE_NAME_BYTES
                || !name.ends_with(".rs")
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            {
                return None;
            }
            Some(format!("{name}:{}", location.line()))
        });
        save(frames(), source);
        previous(info);
    }));
}

fn frames() -> Vec<String> {
    let mut names = Vec::new();
    let mut depth = 0;

    #[cfg(windows)]
    // SAFETY: A null module name requests the current executable's image base.
    let base = unsafe {
        windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as usize
    };

    backtrace::trace(|frame| {
        depth += 1;

        #[cfg(windows)]
        if frame.module_base_address().map(|base| base as usize) == Some(base) {
            if let Some(offset) = (frame.ip() as usize).saturating_sub(1).checked_sub(base) {
                if let Some(name) = super::symbols::resolve(offset as u64) {
                    push_name(&mut names, name);
                    return depth < MAX_STACK_DEPTH && names.len() < MAX_FRAMES;
                }
            }
        }

        backtrace::resolve_frame(frame, |symbol| {
            if let Some(name) = symbol.name() {
                push_name(&mut names, format!("{name:#}"));
            }
        });
        depth < MAX_STACK_DEPTH && names.len() < MAX_FRAMES
    });
    names
}

fn push_name(names: &mut Vec<String>, name: String) {
    if names.len() < MAX_FRAMES
        && name.len() <= MAX_NAME_BYTES
        && name.contains("::")
        && ![
            "__rustc::",
            "backtrace::",
            "core::panicking::",
            "labric_sync::crash::capture::frames",
            "labric_sync::crash::capture::install",
            "std::panic::",
            "std::panicking::",
            "std::rt::",
            "std::sys::backtrace::",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        && name
            .bytes()
            .all(|byte| byte == b' ' || (byte.is_ascii_graphic() && !matches!(byte, b'/' | b'\\')))
    {
        names.push(name);
    }
}

#[cfg(feature = "crash-smoke-test")]
pub(super) fn smoke_test() {
    if std::env::args_os().nth(1).as_deref() == Some("--crash-smoke-panic".as_ref()) {
        smoke_panic();
    }
}

#[cfg(feature = "crash-smoke-test")]
#[inline(never)]
fn smoke_panic() -> ! {
    panic!("/Users/labric-smoke-private/pairing.json token=labric-smoke-private");
}
