use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

const GENERATOR: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));
const PREFIX: &str = ".cvmfsbundle-";
const SUFFIX: &str = ".cvmfsbundle";

/// The bundle spec format understood by the cvmfs client
/// (cvmfs/file_bundle.h). Unknown keys are ignored by the client, so
/// generated_by and origin are safe to add; they let `clean`, stale-spec
/// removal and the overwrite check tell our specs from hand-written ones.
#[derive(Serialize, Deserialize)]
struct SpecFile {
    name: String,
    version: String,
    encoding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generated_by: Option<String>,
    /// Which subcommand wrote it: `scan` specs are regenerated (and stale
    /// ones removed) by every scan, `trace` specs are left alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    dependencies: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Scan,
    Trace,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Origin::Scan => "scan",
            Origin::Trace => "trace",
        }
    }
}

pub struct SpecWriter {
    pub repo_root: PathBuf,
    pub dry_run: bool,
    pub force: bool,
    pub origin: Origin,
}

pub enum Outcome {
    Written(PathBuf),
    /// A hand-written spec, or for a scan one written by `trace`.
    Kept(PathBuf),
}

/// `.cvmfsbundle-<trigger>.cvmfsbundle`: the suffixed form keeps tools that
/// scan by extension (Lmod for *.lua, Python for *.py) from picking it up.
pub fn spec_path_for(trigger: &Path) -> PathBuf {
    let name = trigger.file_name().unwrap_or_default().to_string_lossy();
    trigger.with_file_name(format!("{PREFIX}{name}{SUFFIX}"))
}

fn plain_spec_path_for(trigger: &Path) -> PathBuf {
    let name = trigger.file_name().unwrap_or_default().to_string_lossy();
    trigger.with_file_name(format!("{PREFIX}{name}"))
}

impl SpecWriter {
    pub fn write(&self, trigger: &Path, deps: &[PathBuf]) -> Result<Outcome> {
        let spec_path = spec_path_for(trigger);
        if spec_path.exists() && !self.force {
            match read_ours(&spec_path) {
                None => return Ok(Outcome::Kept(spec_path)),
                Some(Origin::Trace) if self.origin == Origin::Scan => {
                    return Ok(Outcome::Kept(spec_path))
                }
                Some(_) => {}
            }
        }
        // Both name forms for one trigger fail the publish: a hand-written
        // plain-form spec wins unless --force.
        let plain = plain_spec_path_for(trigger);
        if plain.exists() {
            if !self.force {
                return Ok(Outcome::Kept(plain));
            }
            if !self.dry_run {
                fs::remove_file(&plain).with_context(|| format!("removing {}", plain.display()))?;
            }
        }

        let dependencies = deps
            .iter()
            .map(|dep| self.repo_path(dep))
            .collect::<Result<Vec<String>>>()?;
        let spec = SpecFile {
            name: "CVMFS_BUNDLE".to_string(),
            version: "1.0.0".to_string(),
            encoding: "UTF-8".to_string(),
            generated_by: Some(GENERATOR.to_string()),
            origin: Some(self.origin.as_str().to_string()),
            dependencies,
        };

        if !self.dry_run {
            let mut body = serde_json::to_string_pretty(&spec)?;
            body.push('\n');
            fs::write(&spec_path, body)
                .with_context(|| format!("writing {}", spec_path.display()))?;
        }
        Ok(Outcome::Written(spec_path))
    }

    /// Dependency paths in the spec are absolute from the repository root.
    pub fn repo_path(&self, dep: &Path) -> Result<String> {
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

/// `deps` with each dependency's own spec (as told by `spec_of`) inserted
/// right after it, cut to at most `limit` entries; the flag says whether
/// anything was cut. The client loads a trigger's spec through the cache when
/// the trigger fires; prefetched alongside the trigger, that load is a cache
/// hit instead of a round trip on its single dispatcher thread.
pub fn with_specs(
    deps: &[PathBuf],
    spec_of: impl Fn(&Path) -> Option<PathBuf>,
    limit: usize,
) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::with_capacity(deps.len().min(limit));
    for dep in deps {
        for entry in std::iter::once(dep.clone()).chain(spec_of(dep)) {
            if out.len() >= limit {
                return (out, true);
            }
            out.push(entry);
        }
    }
    (out, false)
}

/// The spec `trigger` has on disk, in either name form.
pub fn on_disk(trigger: &Path) -> Option<PathBuf> {
    [plain_spec_path_for(trigger), spec_path_for(trigger)]
        .into_iter()
        .find(|p| p.is_file())
}

/// The spec on disk that a scan leaves alone (without --force): hand-written
/// or from `trace`. Specs of earlier scans are rewritten or removed.
pub fn kept_by_scan(trigger: &Path) -> Option<PathBuf> {
    let plain = plain_spec_path_for(trigger);
    if plain.is_file() {
        return Some(plain);
    }
    let suffixed = spec_path_for(trigger);
    (suffixed.is_file() && read_ours(&suffixed) != Some(Origin::Scan)).then_some(suffixed)
}

/// The origin of a spec written by this tool, or None for anything else.
fn read_ours(path: &Path) -> Option<Origin> {
    let content = fs::read_to_string(path).ok()?;
    // Like the client, skip leading "#%CVMFS_BUNDLE ..." header lines.
    let mut json = content.as_str();
    while json.starts_with('#') {
        json = json.split_once('\n').map_or("", |(_, rest)| rest);
    }
    let spec: SpecFile = serde_json::from_str(json).ok()?;
    if !spec
        .generated_by
        .is_some_and(|g| g.starts_with(env!("CARGO_PKG_NAME")))
    {
        return None;
    }
    Some(match spec.origin.as_deref() {
        Some("trace") => Origin::Trace,
        _ => Origin::Scan,
    })
}

/// Spec files under `root` written by this tool, optionally only those of
/// one origin.
pub fn find_ours(root: &Path, origin: Option<Origin>) -> Vec<PathBuf> {
    WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| e.file_name().to_string_lossy().starts_with(PREFIX))
        .filter(|e| read_ours(e.path()).is_some_and(|o| origin.is_none_or(|want| want == o)))
        .map(|e| e.into_path())
        .collect()
}

/// Remove specs this tool wrote by scanning `root` earlier that the current
/// scan did not regenerate (their trigger no longer qualifies).
pub fn remove_stale(root: &Path, keep: &HashSet<PathBuf>, dry_run: bool) -> Result<usize> {
    let mut removed = 0;
    for path in find_ours(root, Some(Origin::Scan)) {
        if keep.contains(&path) {
            continue;
        }
        if !dry_run {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
        removed += 1;
    }
    Ok(removed)
}
