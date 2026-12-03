use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::sync::OnceLock;

#[path = "symbol_name.rs"]
mod symbol_name;

// Bound decoding even if the local resource was replaced.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

struct Function {
    address: u64,
    size: u64,
    name: String,
}

pub(super) fn resolve(address: u64) -> Option<String> {
    static MAP: OnceLock<Option<Vec<Function>>> = OnceLock::new();
    let functions = MAP.get_or_init(load).as_ref()?;
    let index = functions.partition_point(|function| function.address <= address);
    let function = functions.get(index.checked_sub(1)?)?;
    (address - function.address < function.size).then(|| function.name.clone())
}

fn load() -> Option<Vec<Function>> {
    let exe = std::env::current_exe().ok()?;
    let file = File::open(exe.with_file_name("crash-symbols.txt")).ok()?;
    let mut lines = BufReader::new(file.take(MAX_BYTES)).lines();
    let sha = option_env!("SYNC_BUILD_SHA").unwrap_or("local");
    if lines.next()?.ok()? != sha {
        return None;
    }

    // dump_syms emits functions ordered by address.
    Some(lines.map_while(Result::ok).filter_map(parse).collect())
}

fn parse(line: String) -> Option<Function> {
    let mut fields = line.splitn(3, '\t');
    let address = u64::from_str_radix(fields.next()?, 16).ok()?;
    let size = u64::from_str_radix(fields.next()?, 16).ok()?;
    let name = fields.next()?;
    symbol_name::allowed(name).then(|| Function {
        address,
        size,
        name: name.to_owned(),
    })
}
