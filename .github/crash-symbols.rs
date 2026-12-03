use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../src-tauri/src/crash/symbol_name.rs"]
mod symbol_name;

const MAP_NAME: &str = "crash-symbols.sym";

fn main() -> Result<(), Box<dyn Error>> {
    let staging = Path::new("src-tauri/target");
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| staging.to_path_buf(), PathBuf::from);
    let mut release_dir = target_dir;
    if let Some(target) = env::var_os("SYNC_BUILD_TARGET").filter(|target| !target.is_empty()) {
        release_dir.push(target);
    }
    release_dir.push("release");
    let debug_dir = env::temp_dir().join(format!("sync-crash-symbols-{}", std::process::id()));
    fs::create_dir_all(&debug_dir)?;

    let exe = release_dir.join(format!("labric-sync{}", env::consts::EXE_SUFFIX));
    let debug_file = if cfg!(target_os = "macos") {
        let debug_file = debug_dir.join("labric-sync.dwarf");
        run(Command::new("dsymutil")
            .arg("-f")
            .arg(&exe)
            .arg("-o")
            .arg(&debug_file))?;
        debug_file
    } else if cfg!(target_os = "windows") {
        ["labric_sync.pdb", "labric-sync.pdb"]
            .iter()
            .map(|name| release_dir.join(name))
            .find(|path| path.is_file())
            .ok_or("missing PDB for labric-sync.exe")?
    } else {
        exe.clone()
    };

    let raw_symbols = debug_dir.join("unfiltered-crash-symbols.sym");
    let mut dump = Command::new("dump_syms");
    dump.arg("--output").arg(&raw_symbols);
    if let Ok(arch) = env::var("TAURI_ENV_ARCH") {
        let arch = if arch == "aarch64" { "arm64" } else { &arch };
        dump.args(["--arch", arch]);
    }
    run(dump.arg(&debug_file))?;
    let count = write_map(&raw_symbols, &staging.join(MAP_NAME))?;
    fs::remove_dir_all(debug_dir)?;
    // Keep raw debug information outside of public packages. Local builds keep
    // their debug information so repeated bundling can regenerate the map.
    if env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
        if cfg!(target_os = "macos") {
            run(Command::new("strip").arg("-S").arg(&exe))?;
        } else if cfg!(target_os = "linux") {
            run(Command::new("objcopy").arg("--strip-debug").arg(&exe))?;
        }
    }
    println!("Prepared {count} crash symbols");
    Ok(())
}

fn run(command: &mut Command) -> Result<(), Box<dyn Error>> {
    if !command.status()?.success() {
        return Err(format!("{} failed", command.get_program().to_string_lossy()).into());
    }
    Ok(())
}

fn write_map(raw: &Path, path: &Path) -> Result<usize, Box<dyn Error>> {
    let mut lines = BufReader::new(File::open(raw)?).lines();
    let module = lines.next().transpose()?.ok_or("missing symbol module")?;
    let mut header = module.split_ascii_whitespace();
    let (Some("MODULE"), Some(platform), Some(arch), Some(id)) =
        (header.next(), header.next(), header.next(), header.next())
    else {
        return Err("invalid symbol module".into());
    };
    let mut map = BufWriter::new(File::create(path)?);
    writeln!(map, "MODULE {platform} {arch} {id} labric-sync")?;

    let mut count = 0;
    for line in lines {
        let line = line?;
        let Some(record) = line.strip_prefix("FUNC ") else {
            continue;
        };
        let mut fields = record.strip_prefix("m ").unwrap_or(record).splitn(4, ' ');
        let Some(name) = fields.nth(3) else {
            continue;
        };
        // Only emit function records with path-free names, never FILE or line records.
        if symbol_name::allowed(name) {
            writeln!(map, "{line}")?;
            count += 1;
        }
    }
    if count == 0 {
        return Err("no functions found in the executable debug information".into());
    }
    map.flush()?;
    Ok(count)
}
