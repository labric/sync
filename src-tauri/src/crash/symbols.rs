use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use breakpad_symbols::SymbolFile;

#[path = "symbol_name.rs"]
mod symbol_name;

const MAP_NAME: &str = "crash-symbols.sym";
// Bound work even if a local map has been replaced or corrupted.
const MAX_MAP_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn resolve(build_id: &str, frames: &[u64]) -> Vec<Option<String>> {
    let map = load(build_id);
    frames
        .iter()
        .map(|address| {
            let function = map.as_ref()?.functions.get(*address)?;
            symbol_name::allowed(&function.name).then(|| function.name.clone())
        })
        .collect()
}

fn load(build_id: &str) -> Option<SymbolFile> {
    let id = build_id.parse::<debugid::DebugId>().ok()?;
    let exe = std::env::current_exe().ok()?;
    let map = File::open(map_path(exe.parent()?)).ok()?;
    let symbols = SymbolFile::parse(map.take(MAX_MAP_BYTES), |_| {}).ok()?;
    symbols
        .module_id
        .eq_ignore_ascii_case(&id.breakpad().to_string())
        .then_some(symbols)
}

fn map_path(dir: &std::path::Path) -> PathBuf {
    let resources = if cfg!(target_os = "macos") {
        dir.join("../Resources")
    } else if cfg!(target_os = "linux") {
        dir.join("../lib/Labric Sync")
    } else {
        dir.to_path_buf()
    };
    resources.join(MAP_NAME)
}
