use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn run(args: &[&str]) -> std::process::Output {
    let out = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn scan(root: &Path, extra: &[&str]) {
    let mut args = vec!["scan", "--verify", "never"];
    args.extend_from_slice(extra);
    let root = root.to_str().unwrap();
    args.push(root);
    run(&args);
}

/// `pkg/mod.py` -> its cache, the file clients actually open.
fn pyc(py: &Path) -> PathBuf {
    let stem = py.file_stem().unwrap().to_str().unwrap();
    py.parent()
        .unwrap()
        .join(format!("__pycache__/{stem}.cpython-312.pyc"))
}

fn spec_for(trigger: &Path) -> PathBuf {
    let name = trigger.file_name().unwrap().to_str().unwrap();
    trigger.with_file_name(format!(".cvmfsbundle-{name}.cvmfsbundle"))
}

fn deps(spec: &Path) -> Vec<String> {
    let spec: serde_json::Value = serde_json::from_str(&fs::read_to_string(spec).unwrap()).unwrap();
    assert_eq!(spec["name"], "CVMFS_BUNDLE");
    spec["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().to_string())
        .collect()
}

/// Build a synthetic environment:
///   env/lib/python3.12/site-packages/
///     mypkg/__init__.py       imports .core, mypkg.sub.util, otherpkg, os
///     mypkg/core.py           imports ._speed (extension), json lazily
///     mypkg/_speed.cpython-312-x86_64-linux-gnu.so
///     mypkg/sub/__init__.py
///     mypkg/sub/util.py
///     mypkg/unreferenced.py   must NOT appear in the bundle
///     mypkg/lazy/             never imported by mypkg: its own trigger
///     otherpkg/__init__.py    imports otherpkg.helper
fn build_tree(root: &Path) -> PathBuf {
    let sp = root.join("env/lib/python3.12/site-packages");
    write(
        &sp.join("mypkg/__init__.py"),
        "from . import core\nimport mypkg.sub.util\nimport otherpkg\nimport os\n",
    );
    write(
        &sp.join("mypkg/core.py"),
        "from ._speed import fast\n\ndef f():\n    import json\n",
    );
    write(&sp.join("mypkg/_speed.cpython-312-x86_64-linux-gnu.so"), "");
    write(&sp.join("mypkg/sub/__init__.py"), "");
    write(&sp.join("mypkg/sub/util.py"), "");
    write(&sp.join("mypkg/unreferenced.py"), "");
    write(
        &sp.join("mypkg/lazy/__init__.py"),
        "from . import impl_a, impl_b, impl_c, impl_d\n",
    );
    for m in ["impl_a", "impl_b", "impl_c", "impl_d"] {
        write(&sp.join(format!("mypkg/lazy/{m}.py")), "");
    }
    write(
        &sp.join("otherpkg/__init__.py"),
        "from otherpkg import helper\n",
    );
    write(&sp.join("otherpkg/helper.py"), "");
    sp
}

const BASE: &str = "/env/lib/python3.12/site-packages";

#[test]
fn bundles_list_and_trigger_on_bytecode_caches() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &[]);

    // Caches were written for every module, and the trigger is the cache
    // Python opens, not the source it only stats.
    assert!(pyc(&sp.join("mypkg/unreferenced.py")).is_file());
    let trigger = pyc(&sp.join("mypkg/__init__.py"));
    assert!(!spec_for(&sp.join("mypkg/__init__.py")).exists());
    let deps = deps(&spec_for(&trigger));

    let expect = [
        "mypkg/__pycache__/core.cpython-312.pyc",
        "mypkg/sub/__pycache__/__init__.cpython-312.pyc",
        "mypkg/sub/__pycache__/util.cpython-312.pyc",
        "mypkg/_speed.cpython-312-x86_64-linux-gnu.so",
        // Module-level imports are followed across packages.
        "otherpkg/__pycache__/__init__.cpython-312.pyc",
        "otherpkg/__pycache__/helper.cpython-312.pyc",
    ];
    for e in expect {
        assert!(
            deps.contains(&format!("{BASE}/{e}")),
            "{e} missing: {deps:?}"
        );
    }
    assert!(!deps.iter().any(|d| d.ends_with(".py")), "{deps:?}");
    assert!(!deps.iter().any(|d| d.contains("unreferenced")));
    assert!(!deps.iter().any(|d| d.contains("/lazy/")));
    assert!(!deps.contains(&format!(
        "{BASE}/mypkg/__pycache__/__init__.cpython-312.pyc"
    )));
}

#[test]
fn no_cross_package_lists_but_does_not_follow() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &["--no-cross-package"]);
    let deps = deps(&spec_for(&pyc(&sp.join("mypkg/__init__.py"))));
    assert!(deps.contains(&format!(
        "{BASE}/otherpkg/__pycache__/__init__.cpython-312.pyc"
    )));
    assert!(!deps.iter().any(|d| d.contains("helper")));
}

#[test]
fn eager_subpackages_get_no_spec_while_lazy_ones_do() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &["--min-files", "1"]);

    // mypkg.sub is eagerly imported by mypkg/__init__.py: its files are in
    // the parent bundle, so a nested trigger would be pure overhead.
    assert!(!spec_for(&pyc(&sp.join("mypkg/sub/__init__.py"))).exists());
    // mypkg.lazy is never imported by the parent: it needs its own trigger.
    let deps = deps(&spec_for(&pyc(&sp.join("mypkg/lazy/__init__.py"))));
    assert!(deps
        .iter()
        .any(|d| d.ends_with("lazy/__pycache__/impl_a.cpython-312.pyc")));
    // ...without repeating what mypkg's bundle already prefetched.
    assert!(!deps.iter().any(|d| d.contains("core.cpython")));
}

#[test]
fn type_checking_and_pep810_imports_are_excluded() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = tmp.path().join("env/lib/python3.15/site-packages");
    write(
        &sp.join("app/__init__.py"),
        "from typing import TYPE_CHECKING\nfrom app import core, e1, e2, e3\n\
         lazy import app.heavy\nlazy from app import tool\n\
         if TYPE_CHECKING:\n    from app import typed\n",
    );
    for m in ["core", "e1", "e2", "e3", "typed"] {
        write(&sp.join(format!("app/{m}.py")), "");
    }
    write(
        &sp.join("app/heavy/__init__.py"),
        "from . import h1, h2, h3, h4\n",
    );
    for m in ["h1", "h2", "h3", "h4"] {
        write(&sp.join(format!("app/heavy/{m}.py")), "");
    }
    // A lazily-imported plain module: opening its cache is the first fetch
    // reification performs, so it gets a spec of its own.
    write(&sp.join("app/tool.py"), "from app import t1, t2, t3, t4\n");
    for m in ["t1", "t2", "t3", "t4"] {
        write(&sp.join(format!("app/{m}.py")), "");
    }
    scan(tmp.path(), &[]);

    let cache = |p: &str| {
        let py = sp.join(p);
        let stem = py.file_stem().unwrap().to_str().unwrap().to_string();
        py.parent()
            .unwrap()
            .join(format!("__pycache__/{stem}.cpython-315.pyc"))
    };
    let app = deps(&spec_for(&cache("app/__init__.py"))).join(" ");
    assert!(app.contains("e1.cpython-315.pyc"));
    assert!(!app.contains("heavy"));
    assert!(!app.contains("tool"));
    assert!(!app.contains("typed"));
    assert!(spec_for(&cache("app/heavy/__init__.py")).exists());
    assert!(deps(&spec_for(&cache("app/tool.py")))
        .join(" ")
        .contains("t1.cpython-315.pyc"));
}

#[test]
fn checked_hash_caches_are_replaced_and_valid_ones_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &[]);
    let core = pyc(&sp.join("mypkg/core.py"));
    let sub = pyc(&sp.join("mypkg/sub/util.py"));
    // Mark one cache checked-hash (flags 3): the client would read the
    // source on every import.
    let mut bytes = fs::read(&core).unwrap();
    bytes[4] = 3;
    fs::write(&core, &bytes).unwrap();
    let sub_before = fs::metadata(&sub).unwrap().modified().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    scan(tmp.path(), &[]);
    assert_eq!(fs::read(&core).unwrap()[4], 0);
    assert_eq!(fs::metadata(&sub).unwrap().modified().unwrap(), sub_before);
}

#[test]
fn foreign_specs_are_preserved_and_clean_removes_ours() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    let trigger = pyc(&sp.join("mypkg/__init__.py"));
    let handwritten = spec_for(&trigger);
    write(
        &handwritten,
        r#"{"name": "CVMFS_BUNDLE", "version": "1.0.0", "encoding": "UTF-8", "dependencies": ["/x"]}"#,
    );
    scan(tmp.path(), &[]);
    assert_eq!(deps(&handwritten).len(), 1);

    // With --force it is replaced, and clean then removes it.
    scan(tmp.path(), &["--force"]);
    assert!(fs::read_to_string(&handwritten)
        .unwrap()
        .contains("generated_by"));
    run(&["clean", tmp.path().to_str().unwrap()]);
    assert!(!handwritten.exists());
}

#[test]
fn plain_form_spec_blocks_the_suffixed_one() {
    // Both name forms for one trigger fail the publish.
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    let trigger = pyc(&sp.join("mypkg/__init__.py"));
    let plain = trigger.with_file_name(".cvmfsbundle-__init__.cpython-312.pyc");
    write(
        &plain,
        r#"{"name": "CVMFS_BUNDLE", "version": "1.0.0", "encoding": "UTF-8", "dependencies": ["/x"]}"#,
    );
    scan(tmp.path(), &[]);
    assert!(!spec_for(&trigger).exists());
    scan(tmp.path(), &["--force"]);
    assert!(spec_for(&trigger).exists());
    assert!(!plain.exists());
}

#[test]
fn stale_specs_are_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &["--min-files", "1"]);
    let lazy = spec_for(&pyc(&sp.join("mypkg/lazy/__init__.py")));
    assert!(lazy.exists());
    // Now mypkg imports mypkg.lazy eagerly: its spec becomes redundant.
    write(
        &sp.join("mypkg/__init__.py"),
        "from . import core, lazy\nimport mypkg.sub.util\nimport otherpkg\n",
    );
    scan(tmp.path(), &["--min-files", "1"]);
    assert!(!lazy.exists());
}

#[test]
fn small_bundles_are_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &["--min-files", "7"]);
    assert!(!spec_for(&pyc(&sp.join("mypkg/__init__.py"))).exists());
}

#[test]
fn trace_writes_one_spec_in_open_order() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for f in ["before", "trigger.sh", "b", "a", "dir/c"] {
        write(&root.join(f), "x");
    }
    let list = root.join("list.txt");
    let lines: Vec<String> = [
        "before",
        "trigger.sh",
        "b",
        "dir",
        "a",
        "b",
        "dir/c",
        "/etc/hostname",
    ]
    .iter()
    .map(|f| {
        if f.starts_with('/') {
            f.to_string()
        } else {
            root.join(f).display().to_string()
        }
    })
    .collect();
    fs::write(&list, lines.join("\n")).unwrap();
    run(&[
        "trace",
        "--trigger",
        root.join("trigger.sh").to_str().unwrap(),
        "--repo-root",
        root.to_str().unwrap(),
        list.to_str().unwrap(),
    ]);
    assert_eq!(
        deps(&spec_for(&root.join("trigger.sh"))),
        ["/b", "/a", "/dir/c"]
    );
}

#[test]
fn bundles_prefetch_the_specs_of_triggers_they_contain() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    scan(tmp.path(), &["--min-files", "1"]);
    // otherpkg has a spec of its own (nothing imports it first), and its
    // trigger is in mypkg's bundle: the spec must follow the trigger.
    let other = pyc(&sp.join("otherpkg/__init__.py"));
    assert!(spec_for(&other).is_file());
    let deps = deps(&spec_for(&pyc(&sp.join("mypkg/__init__.py"))));
    let at = deps
        .iter()
        .position(|d| d == &format!("{BASE}/otherpkg/__pycache__/__init__.cpython-312.pyc"))
        .unwrap();
    assert_eq!(
        deps[at + 1],
        format!("{BASE}/otherpkg/__pycache__/.cvmfsbundle-__init__.cpython-312.pyc.cvmfsbundle")
    );
}

#[test]
fn stdlib_triggers_packages_skips_plain_stdlib_modules() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("env/lib/python3.12");
    write(&lib.join("os.py"), "");
    for m in ["a", "b", "c", "d"] {
        write(&lib.join(format!("{m}.py")), "");
    }
    write(&lib.join("plainmod.py"), "import a, b, c, d\n");
    write(&lib.join("stdpkg/__init__.py"), "import a, b, c, d\n");
    write(&lib.join("site-packages/sitemod.py"), "import a, b, c, d\n");
    let cache = |p: &str| pyc(&lib.join(p));

    scan(tmp.path(), &["--stdlib-triggers", "all"]);
    assert!(spec_for(&cache("plainmod.py")).is_file());
    scan(tmp.path(), &[]);
    assert!(!spec_for(&cache("plainmod.py")).exists());
    assert!(spec_for(&cache("stdpkg/__init__.py")).is_file());
    assert!(spec_for(&cache("site-packages/sitemod.py")).is_file());
}

/// A stand-in for the installation's interpreter that answers the startup
/// probe with a fixed list.
#[cfg(unix)]
fn fake_python(prefix: &Path, lines: &[String]) {
    use std::os::unix::fs::PermissionsExt;
    let python = prefix.join("bin/python3.12");
    let body: String = lines
        .iter()
        .map(|l| format!("printf '%s\\n' '{l}'\n"))
        .collect();
    write(&python, &format!("#!/bin/sh\n{body}"));
    fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn frozen_and_startup_modules_are_left_out() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path().join("env");
    let lib = prefix.join("lib/python3.12");
    write(&lib.join("os.py"), "import posixpath\n");
    write(&lib.join("posixpath.py"), "");
    write(&lib.join("enc.py"), "import aliases\n");
    write(&lib.join("aliases.py"), "");
    for m in ["a", "b", "c", "d"] {
        write(&lib.join(format!("{m}.py")), "");
    }
    write(
        &lib.join("site-packages/user.py"),
        "import os, enc, aliases, a, b, c, d\n",
    );
    let lib = lib.canonicalize().unwrap();
    fake_python(
        &prefix,
        &[
            format!("frozen\t{}", lib.join("os.py").display()),
            format!("frozen\t{}", lib.join("posixpath.py").display()),
            format!("loaded\t{}", lib.join("os.py").display()),
            format!("loaded\t{}", lib.join("enc.py").display()),
            format!("loaded\t{}", lib.join("aliases.py").display()),
        ],
    );
    scan(
        tmp.path(),
        &["--min-files", "1", "--stdlib-triggers", "all"],
    );

    assert!(
        !spec_for(&pyc(&lib.join("os.py"))).exists(),
        "frozen: never opened"
    );
    let user = deps(&spec_for(&pyc(&lib.join("site-packages/user.py"))));
    assert!(user
        .iter()
        .all(|d| !d.contains("/os.") && !d.contains("/posixpath.")));
    assert!(user
        .iter()
        .all(|d| !d.contains("/enc.") && !d.contains("/aliases.")));
    assert!(user.iter().any(|d| d.ends_with("/a.cpython-312.pyc")));
    // What startup reads is fetched when the interpreter itself is opened,
    // in the order it is read.
    let python = spec_for(&prefix.join("bin/python3.12"));
    let names: Vec<String> = deps(&python)
        .iter()
        .map(|d| d.rsplit('/').next().unwrap().to_string())
        .collect();
    assert_eq!(names, ["enc.cpython-312.pyc", "aliases.cpython-312.pyc"]);
    assert!(!spec_for(&pyc(&lib.join("enc.py"))).exists());

    // Without that bundle, a startup module's own lists what it loads.
    scan(
        tmp.path(),
        &[
            "--min-files",
            "1",
            "--stdlib-triggers",
            "all",
            "--no-startup-bundle",
        ],
    );
    assert!(!python.exists());
    let enc = deps(&spec_for(&pyc(&lib.join("enc.py"))));
    assert!(enc.iter().any(|d| d.ends_with("/aliases.cpython-312.pyc")));
}

#[test]
fn max_files_counts_written_specs_only() {
    // Ten plain modules without specs of their own fill a cap of ten...
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("env/lib/python3.12/site-packages");
    let names: Vec<String> = (0..10).map(|i| format!("m{i}")).collect();
    for m in &names {
        write(&lib.join(format!("{m}.py")), "");
    }
    write(
        &lib.join("app.py"),
        &format!("import {}\n", names.join(", ")),
    );
    scan(tmp.path(), &["--max-files", "10"]);
    assert_eq!(deps(&spec_for(&pyc(&lib.join("app.py")))).len(), 10);

    // ...while one that does have a spec takes two entries.
    write(&lib.join("m0.py"), "import x1, x2, x3, x4\n");
    for m in ["x1", "x2", "x3", "x4"] {
        write(&lib.join(format!("{m}.py")), "");
    }
    scan(tmp.path(), &["--max-files", "10"]);
    let app = deps(&spec_for(&pyc(&lib.join("app.py"))));
    assert_eq!(app.len(), 10);
    assert!(app[1].ends_with(".cvmfsbundle-m0.cpython-312.pyc.cvmfsbundle"));
}

/// Every file under `root` with its content.
fn snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let content = fs::read(&p).unwrap();
                out.insert(p, content);
            }
        }
    }
    out
}

/// An interpreter whose startup probe leaves a file behind unless run with
/// -B, and whose py_compile worker appends CPYTHON to Serc's output.
#[cfg(unix)]
fn worker_python(prefix: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let python = prefix.join("bin/python3.12");
    write(
        &python,
        r#"#!/bin/sh
case " $* " in *" -B "*) ;; *) touch "$0.wrote-bytecode" ;; esac
case " $* " in *" -S "*) ;; *) exit 0 ;; esac
tab=$(printf '\t')
tr '\000' '\t' | while IFS="$tab" read -r src out serc; do
  { cat "$serc"; printf CPYTHON; } > "$out"
  echo differs
done
"#,
    );
    fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn dry_run_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    build_tree(tmp.path());
    worker_python(&tmp.path().join("env"));
    let before = snapshot(tmp.path());
    let root = tmp.path().to_str().unwrap();
    run(&["scan", "--dry-run", root]);
    run(&["compile", "--dry-run", root]);
    assert!(snapshot(tmp.path()) == before);
}

#[cfg(unix)]
#[test]
fn verified_caches_are_cpythons() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    worker_python(&tmp.path().join("env"));
    let root = tmp.path().to_str().unwrap();
    run(&["compile", "--verify", "always", root]);
    let core = fs::read(pyc(&sp.join("mypkg/core.py"))).unwrap();
    assert!(core.ends_with(b"CPYTHON"));
}

#[test]
fn stale_caches_are_rewritten_in_the_requested_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    let root = tmp.path().to_str().unwrap();
    let core = sp.join("mypkg/core.py");
    run(&["compile", "--verify", "never", root]);
    let old = fs::read(pyc(&core)).unwrap();
    assert_eq!(old[4], 0);
    write(
        &core,
        "changed = 'longer than before, so the size differs too'\n",
    );
    run(&["compile", "--verify", "never", root]);
    assert_ne!(fs::read(pyc(&core)).unwrap(), old);

    let mode = ["--invalidation-mode", "unchecked-hash"];
    run(&["compile", "--verify", "never", mode[0], mode[1], root]);
    assert_eq!(fs::read(pyc(&core)).unwrap()[4], 1);
}

#[test]
fn function_level_imports_come_after_eager_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = tmp.path().join("env/lib/python3.12/site-packages");
    write(
        &sp.join("p/__init__.py"),
        "def f():\n    from p import late\n\nfrom p import now\n",
    );
    write(&sp.join("p/late.py"), "");
    write(&sp.join("p/now.py"), "");
    scan(tmp.path(), &["--min-files", "1"]);
    let deps = deps(&spec_for(&pyc(&sp.join("p/__init__.py"))));
    let at = |m: &str| {
        deps.iter()
            .position(|d| d.contains(&format!("/{m}.")))
            .unwrap()
    };
    assert!(at("now") < at("late"));
}

#[test]
fn rescans_keep_trace_specs_and_never_list_removed_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    let root = tmp.path().to_str().unwrap();
    scan(tmp.path(), &["--min-files", "1"]);
    let traced = pyc(&sp.join("mypkg/core.py"));
    let list = tmp.path().join("list.txt");
    write(&list, sp.join("otherpkg/helper.py").to_str().unwrap());
    let trigger = traced.to_str().unwrap();
    run(&[
        "trace",
        "--trigger",
        trigger,
        "--repo-root",
        root,
        list.to_str().unwrap(),
    ]);
    let before = fs::read(spec_for(&traced)).unwrap();

    // otherpkg's spec no longer qualifies and is removed by this scan.
    assert!(spec_for(&pyc(&sp.join("otherpkg/__init__.py"))).exists());
    scan(tmp.path(), &["--min-files", "4"]);
    assert!(!spec_for(&pyc(&sp.join("otherpkg/__init__.py"))).exists());
    assert_eq!(fs::read(spec_for(&traced)).unwrap(), before);
    let mut listed_trace_spec = false;
    for spec in walkdir_specs(tmp.path()) {
        for d in deps(&spec) {
            assert!(tmp.path().join(&d[1..]).is_file(), "{d} does not exist");
            listed_trace_spec |= d.contains(".cvmfsbundle-core.");
        }
    }
    assert!(listed_trace_spec);
}

#[cfg(unix)]
#[test]
fn symlinked_modules_are_no_triggers() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    std::os::unix::fs::symlink(sp.join("mypkg/__init__.py"), sp.join("link.py")).unwrap();
    scan(tmp.path(), &["--min-files", "1"]);
    assert!(!walkdir_specs(tmp.path())
        .iter()
        .any(|s| s.to_str().unwrap().contains("bundle-link.")));
}

fn fails(args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(args)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{args:?} should fail");
}

#[test]
fn unusable_input_fails_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    let trigger = sp.join("mypkg/core.py");
    let list = tmp.path().join("list.txt");
    write(&list, "/etc/hostname\n/nonexistent\n");
    let before = snapshot(tmp.path());
    let root = tmp.path().to_str().unwrap();
    let trigger = trigger.to_str().unwrap();
    // Nothing to prefetch.
    fails(&[
        "trace",
        "--trigger",
        trigger,
        "--repo-root",
        root,
        list.to_str().unwrap(),
    ]);
    // The stdlib of this site-packages is outside the detected root.
    write(&sp.join("../os.py"), "");
    let before = {
        let mut b = before;
        b.insert(sp.join("../os.py").canonicalize().unwrap(), Vec::new());
        b
    };
    fails(&["scan", "--verify", "never", sp.to_str().unwrap()]);
    fails(&["clean", "/nonexistent"]);
    assert!(snapshot(tmp.path()) == before);
}

fn walkdir_specs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".cvmfsbundle-")
            {
                out.push(p);
            }
        }
    }
    out
}

/// Every directory under `root` holding a `.cvmfscatalog`, relative to it.
fn markers(root: &Path) -> Vec<String> {
    let mut found: Vec<String> = snapshot(root)
        .into_keys()
        .filter(|p| p.file_name().is_some_and(|n| n == ".cvmfscatalog"))
        .map(|p| {
            let dir = p.parent().unwrap();
            let dir = dir.strip_prefix(root).unwrap_or(dir);
            dir.to_str().unwrap().to_string()
        })
        .collect();
    found.sort();
    found
}

#[test]
fn optimize_does_what_scan_and_catalogs_do() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());
    fill(&sp.join("big"), 60);
    let root = tmp.path().to_str().unwrap();
    let args = ["--min-entries", "50", root];
    let before = snapshot(tmp.path());
    run(&[&["optimize", "--dry-run"], &args[..]].concat());
    assert!(snapshot(tmp.path()) == before);

    run(&[&["optimize"], &args[..]].concat());
    assert!(pyc(&sp.join("mypkg/core.py")).is_file());
    assert!(spec_for(&pyc(&sp.join("mypkg/__init__.py"))).is_file());
    assert!(markers(tmp.path()).contains(&"env/lib/python3.12/site-packages/big".to_string()));

    let optimized = snapshot(tmp.path());
    run(&["scan", root]);
    run(&[&["catalogs"], &args[..]].concat());
    run(&[&["optimize"], &args[..]].concat());
    assert!(snapshot(tmp.path()) == optimized);
}

fn fill(dir: &Path, files: usize) {
    for i in 0..files {
        write(&dir.join(format!("f{i}")), "");
    }
}

#[test]
fn catalogs_split_packages_and_rarely_used_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let env = tmp.path().join("env");
    let lib = env.join("lib/python3.12");
    write(&lib.join("os.py"), "");
    fill(&env.join("bin"), 60);
    fill(&lib.join("__pycache__"), 60);
    fill(&lib.join("lib-dynload"), 60);
    fill(&lib.join("site-packages/big/sub"), 60);
    fill(&lib.join("site-packages/small"), 5);
    fill(&env.join("lib/perl5"), 60);
    fill(&env.join("include"), 12);
    fill(&env.join("man"), 3);
    fill(&env.join("share/docs"), 60);
    fill(&env.join("share/misc"), 12);
    fill(&env.join("share/theirs"), 2);
    write(&env.join("share/theirs/.cvmfscatalog"), "");

    let args = ["catalogs", "--min-entries", "50"];
    let run_on = |extra: &[&str]| {
        let mut all = args.to_vec();
        all.extend_from_slice(extra);
        all.push(tmp.path().to_str().unwrap());
        run(&all);
    };
    let before = snapshot(tmp.path());
    run_on(&["--dry-run"]);
    assert_eq!(snapshot(tmp.path()), before);

    run_on(&[]);
    let expected = [
        "env",
        "env/include",
        "env/lib/perl5",
        "env/lib/python3.12/site-packages/big",
        "env/share",
        "env/share/docs",
        "env/share/theirs",
    ];
    assert_eq!(markers(tmp.path()), expected);
    // Its own markers do not change what a second run decides.
    let first = snapshot(tmp.path());
    run_on(&[]);
    assert_eq!(snapshot(tmp.path()), first);

    // What no longer qualifies is removed, markers of others never are.
    run(&[
        "catalogs",
        "--min-entries",
        "100000",
        tmp.path().to_str().unwrap(),
    ]);
    assert_eq!(markers(tmp.path()), ["env/share/theirs"]);
    run_on(&[]);
    run(&["clean", tmp.path().to_str().unwrap()]);
    assert_eq!(snapshot(tmp.path()), before);
}
