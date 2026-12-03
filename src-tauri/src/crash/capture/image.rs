use std::ops::Range;
use std::path::Path;

use debugid::DebugId;
use object::{Object, ObjectSection, ObjectSegment, SectionKind};
use uuid::Uuid;

use super::MAX_FRAMES;

pub(super) struct Executable {
    pub(super) id: DebugId,
    base: u64,
    code: Vec<Range<u64>>,
}

impl Executable {
    pub(super) fn current() -> Option<Self> {
        let bytes = std::fs::read(std::env::current_exe().ok()?).ok()?;
        let image = object::File::parse(&*bytes).ok()?;
        let id = debug_id(&image)?;
        // PE stores its preferred base directly. Mach-O and ELF map the
        // file's header in the first file-backed segment.
        let preferred_base = if cfg!(windows) {
            image.relative_address_base()
        } else {
            image
                .segments()
                .find(|segment| {
                    let (offset, size) = segment.file_range();
                    offset == 0 && size > 0
                })?
                .address()
        };
        let code = image
            .sections()
            .filter(|section| section.kind() == SectionKind::Text)
            .filter_map(|section| {
                let start = section.address().checked_sub(preferred_base)?;
                let end = start.checked_add(section.size())?;
                Some(start..end)
            })
            .collect();
        Some(Self {
            id,
            base: loaded_base()?,
            code,
        })
    }

    pub(super) fn panic_frames(&self) -> Vec<u64> {
        let mut frames = Vec::new();
        backtrace::trace(|frame| {
            // Unwinding returns the address after the call on this stack.
            let call = (frame.ip() as u64).saturating_sub(1);
            if let Some(relative) = call.checked_sub(self.base) {
                if self.code.iter().any(|range| range.contains(&relative)) {
                    frames.push(relative);
                }
            }
            frames.len() < MAX_FRAMES
        });
        frames
    }
}

pub(super) fn read_debug_id(path: &Path) -> Option<DebugId> {
    let bytes = std::fs::read(path).ok()?;
    debug_id(&object::File::parse(&*bytes).ok()?)
}

fn debug_id(image: &object::File<'_>) -> Option<DebugId> {
    let id = match image.format() {
        object::BinaryFormat::MachO => {
            DebugId::from_uuid(Uuid::from_bytes(image.mach_uuid().ok()??))
        }
        object::BinaryFormat::Pe => {
            let pdb = image.pdb_info().ok()??;
            DebugId::from_guid_age(&pdb.guid(), pdb.age()).ok()?
        }
        object::BinaryFormat::Elf => {
            let build_id = image.build_id().ok()??;
            // Breakpad and Symbolic interpret the first sixteen build-ID
            // bytes as a GUID in the ELF image's byte order.
            let mut guid = [0; 16];
            let count = guid.len().min(build_id.len());
            guid[..count].copy_from_slice(&build_id[..count]);
            if image.is_little_endian() {
                DebugId::from_guid_age(&guid, 0).ok()?
            } else {
                DebugId::from_uuid(Uuid::from_bytes(guid))
            }
        }
        _ => return None,
    };
    (!id.is_nil()).then_some(id)
}

#[cfg(unix)]
fn loaded_base() -> Option<u64> {
    // SAFETY: The pointer is an instruction in the main executable. dladdr
    // initializes the output on success, and its string fields are not read.
    unsafe {
        let mut info = std::mem::MaybeUninit::<libc::Dl_info>::uninit();
        let found = libc::dladdr((loaded_base as *const ()).cast(), info.as_mut_ptr());
        (found != 0).then(|| info.assume_init().dli_fbase as u64)
    }
}

#[cfg(windows)]
fn loaded_base() -> Option<u64> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: A null name asks Windows for the current executable's handle,
    // whose value is the loaded image base.
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    (!module.is_null()).then_some(module as u64)
}
