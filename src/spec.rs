use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::analyze::Bundle;

const GENERATOR: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));

/// The .cvmfsbundle file format understood by the cvmfs client
/// (cvmfs/file_bundle.h). Unknown keys are ignored by the client, so
/// generated_by is safe to add and lets `clean` and the overwrite check
/// distinguish our specs from hand-written ones.
#[derive(Serialize, Deserialize)]
struct SpecFile {
    name: String,
    version: String,
    encoding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generated_by: Option<String>,
    dependencies: Vec<String>,
}

pub struct SpecWriter {
    pub repo_root: PathBuf,
    pub prefix: &'static str,
    pub dry_run: bool,
    pub force: bool,
}

pub enum Outcome {
    Written(PathBuf),
    SkippedForeign(PathBuf),
    SkippedEmpty,
}

#[derive(Default)]
pub struct Totals {
    pub written: usize,
    pub skipped_empty: usize,
    pub skipped_foreign: usize,
    pub skipped_too_big: usize,
    pub skipped_too_small: usize,
}

impl SpecWriter {
    pub fn write(&self, bundle: &Bundle) -> Result<Outcome> {
        if bundle.deps.is_empty() {
            return Ok(Outcome::SkippedEmpty);
        }
        let spec_path = self.spec_path_for(&bundle.trigger);
        if spec_path.exists() && !self.force && !is_ours(&spec_path) {
            return Ok(Outcome::SkippedForeign(spec_path));
        }

        let dependencies: Result<Vec<String>> =
            bundle.deps.iter().map(|dep| self.repo_path(dep)).collect();
        let spec = SpecFile {
            name: "CVMFS_BUNDLE".to_string(),
            version: "1.0.0".to_string(),
            encoding: "UTF-8".to_string(),
            generated_by: Some(GENERATOR.to_string()),
            dependencies: dependencies?,
        };

        if !self.dry_run {
            let mut body = serde_json::to_string_pretty(&spec)?;
            body.push('\n');
            fs::write(&spec_path, body)
                .with_context(|| format!("writing {}", spec_path.display()))?;
        }
        Ok(Outcome::Written(spec_path))
    }

    fn spec_path_for(&self, trigger: &Path) -> PathBuf {
        let dir = trigger.parent().unwrap_or_else(|| Path::new("."));
        let name = trigger.file_name().unwrap_or_default().to_string_lossy();
        dir.join(format!("{}{}", self.prefix, name))
    }

    /// Dependency paths in the spec are absolute from the repository root.
    fn repo_path(&self, dep: &Path) -> Result<String> {
        let rel = dep.strip_prefix(&self.repo_root).with_context(|| {
            format!(
                "{} is outside the repository root {}",
                dep.display(),
                self.repo_root.display()
            )
        })?;
        Ok(format!("/{}", rel.display()))
    }
}

/// True if the file is a bundle spec written by this tool.
pub fn is_ours(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    // Tolerate the optional "#%CVMFS_BUNDLE ..." comment header.
    let json_start = content
        .lines()
        .scan(0usize, |offset, line| {
            let this = *offset;
            *offset += line.len() + 1;
            Some((this, line))
        })
        .find(|(_, line)| !line.starts_with('#'))
        .map(|(offset, _)| offset)
        .unwrap_or(0);
    let Ok(spec) = serde_json::from_str::<SpecFile>(&content[json_start..]) else {
        return false;
    };
    spec.generated_by
        .is_some_and(|g| g.starts_with(env!("CARGO_PKG_NAME")))
}
