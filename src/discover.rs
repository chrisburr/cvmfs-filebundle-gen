use std::path::{Path, PathBuf};

use walkdir::WalkDir;

/// Find all site-packages directories under root. If root itself is a
/// site-packages directory it is returned directly.
pub fn find_site_packages(root: &Path) -> Vec<PathBuf> {
    if root.file_name().is_some_and(|n| n == "site-packages") {
        return vec![root.to_path_buf()];
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let mut it = WalkDir::new(root).follow_links(false).into_iter();
    while let Some(entry) = it.next() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_dir() {
            continue;
        }
        if entry.file_name() == "site-packages" {
            found.push(entry.path().to_path_buf());
            // Environments do not nest; no need to descend further.
            it.skip_current_dir();
        }
    }
    found.sort();
    found
}
