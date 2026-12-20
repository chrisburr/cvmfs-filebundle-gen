//! Bytecode cache handling: which file a client actually opens for a module,
//! and (re)compiling caches that are missing or stale.
//!
//! On import CPython only stat()s `pkg/mod.py` and opens
//! `pkg/__pycache__/mod.cpython-3XY.pyc`. If that cache is missing or stale it
//! also reads the source and recompiles in memory (the write-back fails on a
//! read-only CVMFS mount), so on every client and every import. Bundles must
//! therefore list (and trigger on) the cache files, and the caches must be
//! valid for that to mean anything.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use rayon::prelude::*;
use walkdir::WalkDir;

/// The CPython version whose caches are read, from a `lib/python3.X` path.
#[derive(Clone, Debug)]
pub struct Target {
    pub minor: u8,
    serc: Option<serc::PythonVersion>,
}

impl Target {
    /// Parse a `python3.X` directory name. Free-threaded (`python3.13t`) and
    /// other ABI variants are rejected rather than guessed at.
    pub fn from_dir_name(name: &str) -> Option<Target> {
        let minor: u8 = name.strip_prefix("python3.")?.parse().ok()?;
        let serc = format!("3.{minor}").parse().ok();
        Some(Target { minor, serc })
    }

    pub fn cache_tag(&self) -> String {
        format!("cpython-3{}", self.minor)
    }

    pub fn can_compile(&self) -> bool {
        self.serc.is_some()
    }

    fn magic(&self) -> Option<[u8; 4]> {
        self.serc.map(|v| v.target().magic_number)
    }

    /// `dir/mod.py` -> `dir/__pycache__/mod.cpython-3X.pyc`
    pub fn pyc_path(&self, py: &Path) -> PathBuf {
        let dir = py.parent().unwrap_or_else(|| Path::new("."));
        let stem = py.file_stem().unwrap_or_default().to_string_lossy();
        dir.join("__pycache__")
            .join(format!("{stem}.{}.pyc", self.cache_tag()))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum InvalidationMode {
    /// Validated against the source's mtime and size (CPython's default).
    /// A source changed later without recompiling is detected and costs a
    /// recompile, never wrong code.
    #[default]
    Timestamp,
    /// Never validated by the client: robust to mtime changes, but a
    /// source changed later without recompiling runs stale bytecode.
    UncheckedHash,
}

impl InvalidationMode {
    fn flags(self) -> u32 {
        match self {
            InvalidationMode::Timestamp => 0,
            InvalidationMode::UncheckedHash => 1,
        }
    }

    fn py_compile_name(self) -> &'static str {
        match self {
            InvalidationMode::Timestamp => "TIMESTAMP",
            InvalidationMode::UncheckedHash => "UNCHECKED_HASH",
        }
    }
}

/// What a client reads when importing a module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheState {
    /// The cache is accepted: only the .pyc is read.
    Valid,
    /// The cache is opened, rejected (stale timestamp, wrong magic) or
    /// checked against the source (checked-hash): both files are read.
    ReadsBoth,
    /// No cache: only the .py is read.
    Missing,
}

impl CacheState {
    /// The files read on import, in the order they are opened.
    pub fn files(self, py: &Path, pyc: &Path) -> Vec<PathBuf> {
        match self {
            CacheState::Valid => vec![pyc.to_path_buf()],
            CacheState::ReadsBoth => vec![pyc.to_path_buf(), py.to_path_buf()],
            CacheState::Missing => vec![py.to_path_buf()],
        }
    }

    /// The file opened first on import: the one a trigger must sit on.
    pub fn trigger(self, py: &Path, pyc: &Path) -> PathBuf {
        match self {
            CacheState::Missing => py.to_path_buf(),
            _ => pyc.to_path_buf(),
        }
    }
}

struct Source {
    bytes: Vec<u8>,
    mtime: u32,
    size: u32,
}

impl Source {
    fn read(py: &Path) -> Option<Source> {
        let meta = fs::metadata(py).ok()?;
        let bytes = fs::read(py).ok()?;
        Some(Source {
            bytes,
            // CPython stores both truncated to 32 bits.
            mtime: meta.mtime() as u32,
            size: meta.size() as u32,
        })
    }
}

/// Classify an existing cache, and whether it is exactly what we would
/// write (same mode, content current) and so must be left alone.
fn classify(
    target: &Target,
    src: &Source,
    pyc: &Path,
    mode: InvalidationMode,
) -> (CacheState, bool) {
    let mut header = [0u8; 16];
    let ok = fs::File::open(pyc)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header))
        .is_ok();
    if !ok {
        return (CacheState::Missing, false);
    }
    if target.magic().is_some_and(|m| m != header[..4]) {
        return (CacheState::ReadsBoth, false);
    }
    let flags = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let current = match flags {
        0 => {
            let mtime = u32::from_le_bytes(header[8..12].try_into().unwrap());
            let size = u32::from_le_bytes(header[12..16].try_into().unwrap());
            mtime == src.mtime && size == src.size
        }
        // Hash-based: only checkable when the target (and so the hash key)
        // is known.
        1 | 3 => target
            .serc
            .is_some_and(|v| v.target().source_hash(&src.bytes) == header[8..16]),
        _ => false,
    };
    let state = match flags {
        0 if current => CacheState::Valid,
        // An unchecked-hash cache is trusted by the client even if stale.
        1 => CacheState::Valid,
        _ => CacheState::ReadsBoth,
    };
    (state, current && flags == mode.flags())
}

pub struct CompileOptions<'a> {
    pub mode: InvalidationMode,
    pub dry_run: bool,
    /// Write (or, with dry_run, plan) caches that are missing or stale.
    pub compile: bool,
    /// The target interpreter: when given, every cache to be written is also
    /// compiled by CPython and CPython's output is what gets written.
    pub verify_with: Option<&'a Path>,
}

#[derive(Default, Debug)]
pub struct CompileStats {
    pub sources: usize,
    pub kept: usize,
    pub written: usize,
    pub failed: usize,
    /// Sources Serc compiled differently from CPython, or failed on while
    /// CPython succeeded (only known when verifying).
    pub serc_mismatch: Vec<PathBuf>,
    pub serc_failed: Vec<PathBuf>,
}

/// Ensure every module under `roots` has a valid cache for `target`, and
/// report what a client would read for each source file afterwards.
pub fn compile_tree(
    roots: &[PathBuf],
    target: &Target,
    opts: &CompileOptions,
) -> Result<(HashMap<PathBuf, CacheState>, CompileStats)> {
    let sources: Vec<PathBuf> = roots
        .iter()
        .flat_map(|root| {
            WalkDir::new(root)
                .into_iter()
                .filter_entry(|e| e.file_name() != "__pycache__")
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter(|e| e.path().extension().is_some_and(|x| x == "py"))
                .map(|e| e.into_path())
        })
        .collect();

    struct Job {
        py: PathBuf,
        pyc: PathBuf,
        serc: Option<Vec<u8>>,
    }

    let compile = opts.compile && target.can_compile();
    let classified: Vec<(PathBuf, CacheState, Option<Job>)> = sources
        .par_iter()
        .filter_map(|py| {
            let src = Source::read(py)?;
            let pyc = target.pyc_path(py);
            let (state, exact) = classify(target, &src, &pyc, opts.mode);
            if exact || !compile {
                return Some((py.clone(), state, None));
            }
            let serc = serc_compile(target, py, &src, opts.mode);
            Some((
                py.clone(),
                state,
                Some(Job {
                    py: py.clone(),
                    pyc,
                    serc,
                }),
            ))
        })
        .collect();

    let mut stats = CompileStats {
        sources: classified.len(),
        ..Default::default()
    };
    let mut states: HashMap<PathBuf, CacheState> = HashMap::new();
    let mut jobs: Vec<Job> = Vec::new();
    for (py, state, job) in classified {
        match job {
            None => {
                stats.kept += 1;
                states.insert(py, state);
            }
            Some(job) => {
                states.insert(py, state);
                jobs.push(job);
            }
        }
    }

    let reference: Vec<Option<Reference>> = match opts.verify_with {
        Some(python) => {
            let pairs: Vec<VerifyJob> = jobs
                .iter()
                .map(|j| (j.py.as_path(), j.serc.as_deref()))
                .collect();
            cpython_compile(python, &pairs, opts.mode)?
                .into_iter()
                .map(Some)
                .collect()
        }
        None => vec![None; jobs.len()],
    };

    let results: Vec<(PathBuf, Result<bool>, bool, bool)> = jobs
        .into_par_iter()
        .zip(reference)
        .map(|(job, reference)| {
            let (serc_failed, mismatch, bytes) = match reference {
                // Verified: CPython's output is what gets written.
                Some(r) => (job.serc.is_none() && r.bytes.is_some(), r.differs, r.bytes),
                None => (false, false, job.serc),
            };
            let outcome = match bytes {
                // Neither compiler accepted it (e.g. Python 2 syntax): CPython
                // would fail to import it too, leave whatever is there.
                None => Ok(false),
                Some(_) if opts.dry_run => Ok(true),
                Some(bytes) => write_atomic(&job.pyc, &bytes).map(|()| true),
            };
            (job.py, outcome, mismatch, serc_failed)
        })
        .collect();

    for (py, outcome, mismatch, serc_failed) in results {
        if mismatch {
            stats.serc_mismatch.push(py.clone());
        }
        if serc_failed {
            stats.serc_failed.push(py.clone());
        }
        if outcome? {
            stats.written += 1;
            states.insert(py, CacheState::Valid);
        } else {
            stats.failed += 1;
        }
    }
    Ok((states, stats))
}

fn serc_compile(
    target: &Target,
    py: &Path,
    src: &Source,
    mode: InvalidationMode,
) -> Option<Vec<u8>> {
    let options = serc::CompileOptions {
        python_version: target.serc?,
        ..Default::default()
    };
    let module = serc::compile_bytes_with_path_and_options(&src.bytes, py, &options).ok()?;
    Some(match mode {
        InvalidationMode::Timestamp => module.to_timestamp_pyc(src.mtime, src.size),
        InvalidationMode::UncheckedHash => module.to_hash_pyc(&src.bytes, false),
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("cache path has no parent")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".cvmfs-filebundle-gen")
        .tempfile_in(dir)
        .with_context(|| format!("creating a temporary file in {}", dir.display()))?;
    tmp.write_all(bytes)?;
    // CPython writes caches with the source's permission bits; plain
    // world-readable is what a repository wants regardless.
    use std::os::unix::fs::PermissionsExt;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Compiles each source with CPython and, given Serc's cache, compares the
/// two. Byte equality is too strict: string interning state accumulates in
/// a process across compilations and changes marshal's reference flags, so
/// the comparison is on the header and the unmarshalled code objects
/// (bytecode, constants, names, line and exception tables).
const PY_COMPILE_WORKER: &str = r#"
import marshal, py_compile, sys
mode = py_compile.PycInvalidationMode[sys.argv[1]]
for line in sys.stdin:
    src, out, serc = line.rstrip("\n").split("\0")
    try:
        py_compile.compile(src, cfile=out, dfile=src, doraise=True, invalidation_mode=mode)
    except Exception:
        print("err", flush=True)
        continue
    if not serc:
        print("ok", flush=True)
        continue
    with open(out, "rb") as f:
        ours = f.read()
    with open(serc, "rb") as f:
        theirs = f.read()
    try:
        same = ours[:16] == theirs[:16] and marshal.loads(ours[16:]) == marshal.loads(theirs[16:])
    except Exception:
        same = False
    print("ok" if same else "differs", flush=True)
"#;

/// A source to compile with CPython, with Serc's cache to compare if any.
type VerifyJob<'a> = (&'a Path, Option<&'a [u8]>);

/// CPython's verdict on one source.
#[derive(Clone)]
struct Reference {
    /// CPython's cache, None if it rejected the source.
    bytes: Option<Vec<u8>>,
    /// Serc's cache was given and is not equivalent.
    differs: bool,
}

/// Compile sources with the target interpreter, in parallel worker
/// processes, comparing with Serc's output where there is one.
fn cpython_compile(
    python: &Path,
    jobs: &[VerifyJob],
    mode: InvalidationMode,
) -> Result<Vec<Reference>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let tmp = tempfile::tempdir()?;
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = jobs.len().div_ceil(workers).max(1);
    let chunks: Vec<(usize, &[VerifyJob])> = jobs.chunks(chunk).enumerate().collect();
    let results: Vec<Result<Vec<Reference>>> = chunks
        .par_iter()
        .map(|(index, chunk)| {
            let mut input = String::new();
            let mut outputs = Vec::with_capacity(chunk.len());
            for (i, (src, serc)) in chunk.iter().enumerate() {
                let out = tmp.path().join(format!("{index}-{i}.pyc"));
                let serc_path = match serc {
                    Some(bytes) => {
                        let p = tmp.path().join(format!("{index}-{i}.serc"));
                        fs::write(&p, bytes)?;
                        p.display().to_string()
                    }
                    None => String::new(),
                };
                input.push_str(&format!("{}\0{}\0{serc_path}\n", src.display(), out.display()));
                outputs.push(out);
            }
            let mut child = Command::new(python)
                .args(["-I", "-S", "-B", "-W", "ignore", "-c", PY_COMPILE_WORKER, mode.py_compile_name()])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .with_context(|| format!("running {}", python.display()))?;
            let mut stdin = child.stdin.take().unwrap();
            let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
            let lines: Vec<String> = BufReader::new(child.stdout.take().unwrap())
                .lines()
                .collect::<Result<_, _>>()?;
            writer.join().expect("writer thread panicked")?;
            let status = child.wait()?;
            if !status.success() || lines.len() != chunk.len() {
                bail!(
                    "{} failed while compiling ({status}); pass --verify never if it cannot run on this host",
                    python.display()
                );
            }
            Ok(lines
                .iter()
                .zip(&outputs)
                .map(|(line, out)| Reference {
                    bytes: (line != "err").then(|| fs::read(out).ok()).flatten(),
                    differs: line == "differs",
                })
                .collect())
        })
        .collect();
    let mut all = Vec::with_capacity(jobs.len());
    for r in results {
        all.extend(r?);
    }
    Ok(all)
}
