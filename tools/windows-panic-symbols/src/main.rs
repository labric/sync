use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use object::Object;

#[path = "../../../src-tauri/src/crash/symbol_name.rs"]
mod symbol_name;

fn main() -> Result<(), Box<dyn Error>> {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("src-tauri/target"));
    let exe = target.join("release/labric-sync.exe");
    let (pdb, debug_id) = linked_pdb(&exe)?;
    let raw = tempfile::NamedTempFile::new()?.into_temp_path();
    let status = Command::new("dump_syms")
        .arg("--output")
        .arg(&raw)
        .arg(pdb)
        .status()?;
    if !status.success() {
        return Err("could not read the Sync executable's debug symbols".into());
    }

    let mut records = BufReader::new(File::open(&raw)?).lines();
    let module = records.next().transpose()?.ok_or("missing symbol module")?;
    if !module
        .split_ascii_whitespace()
        .nth(3)
        .is_some_and(|id| id.eq_ignore_ascii_case(&debug_id))
    {
        return Err("the PDB debug ID does not match labric-sync.exe".into());
    }

    let output = File::create("src-tauri/target/crash-symbols.txt")?;
    let mut map = BufWriter::new(output);
    let sha = std::env::var("SYNC_BUILD_SHA").unwrap_or_else(|_| "local".into());
    writeln!(map, "{sha}")?;
    let mut has_app_function = false;
    for line in records {
        let line = line?;
        let Some(record) = line.strip_prefix("FUNC ") else {
            continue;
        };
        let mut fields = record.strip_prefix("m ").unwrap_or(record).splitn(4, ' ');
        let (Some(address), Some(size), Some(name)) = (fields.next(), fields.next(), fields.nth(1))
        else {
            continue;
        };
        if symbol_name::allowed(name) {
            writeln!(map, "{address}\t{size}\t{name}")?;
            has_app_function |=
                name.contains("labric_sync::") || name.contains("labric_sync_lib::");
        }
    }
    if !has_app_function {
        return Err("no Sync functions found in the executable's PDB".into());
    }
    map.flush()?;
    Ok(())
}

fn linked_pdb(exe: &Path) -> Result<(PathBuf, String), Box<dyn Error>> {
    let bytes = fs::read(exe)?;
    let image = object::File::parse(bytes.as_slice())?;
    let info = image
        .pdb_info()?
        .ok_or("missing CodeView information in labric-sync.exe")?;
    let name = std::str::from_utf8(info.path())?
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .ok_or("missing name in CodeView entry")?;
    let release = exe.parent().ok_or("missing release directory")?;
    // Cargo retains the linker-named PDB under deps when uplifting the executable.
    let pdb = [release.join("deps").join(name), release.join(name)]
        .into_iter()
        .find(|path| path.is_file())
        .ok_or("missing the PDB named in labric-sync.exe")?;
    let id = debugid::DebugId::from_guid_age(&info.guid(), info.age())?;
    Ok((pdb, id.breakpad().to_string()))
}
