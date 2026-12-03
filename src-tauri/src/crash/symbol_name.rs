// Preserve Rust generics and closures while excluding source paths, line breaks, and long names.
const MAX_BYTES: usize = 250;

pub(super) fn allowed(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_BYTES
        && name
            .bytes()
            .all(|byte| byte == b' ' || (byte.is_ascii_graphic() && !matches!(byte, b'/' | b'\\')))
}
