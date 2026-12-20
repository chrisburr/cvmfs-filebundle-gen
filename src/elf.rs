//! Shared-library closures of extension modules: what the dynamic loader
//! opens when an extension module is imported.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The transitive DT_NEEDED closure of `object`, restricted to libraries
/// under `within` (system libraries are not in the repository). Each object
/// is searched for in its own RPATH/RUNPATH (with $ORIGIN expanded), then in
/// `libdir`. Returned in breadth-first order, excluding `object` itself.
pub fn needed_closure(object: &Path, libdir: Option<&Path>, within: &Path) -> Vec<PathBuf> {
    let mut order = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::from([object.to_path_buf()]);
    let mut queue = std::collections::VecDeque::from([object.to_path_buf()]);
    while let Some(current) = queue.pop_front() {
        for lib in direct_needed(&current, libdir) {
            if !lib.starts_with(within) || !seen.insert(lib.clone()) {
                continue;
            }
            order.push(lib.clone());
            queue.push_back(lib);
        }
    }
    order
}

fn direct_needed(object: &Path, libdir: Option<&Path>) -> Vec<PathBuf> {
    let Ok(bytes) = fs::read(object) else {
        return Vec::new();
    };
    let Ok(elf) = goblin::elf::Elf::parse(&bytes) else {
        return Vec::new();
    };
    let origin = object.parent().unwrap_or_else(|| Path::new("/"));
    let search: Vec<PathBuf> = elf
        .rpaths
        .iter()
        .chain(elf.runpaths.iter())
        .flat_map(|p| p.split(':'))
        .filter(|p| !p.is_empty())
        .map(|p| {
            PathBuf::from(
                p.replace("${ORIGIN}", &origin.to_string_lossy())
                    .replace("$ORIGIN", &origin.to_string_lossy()),
            )
        })
        .chain(libdir.map(Path::to_path_buf))
        .collect();
    elf.libraries
        .iter()
        .filter_map(|name| {
            search
                .iter()
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
                .and_then(|p| p.canonicalize().ok())
        })
        .collect()
}
