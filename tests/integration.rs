use std::fs;
use std::path::Path;
use std::process::Command;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Build a synthetic environment:
///   env/lib/python3.12/site-packages/
///     mypkg/__init__.py       imports .core, mypkg.sub.util, otherpkg, os
///     mypkg/core.py           imports ._speed (extension), lazy json
///     mypkg/_speed.cpython-312-x86_64-linux-gnu.so
///     mypkg/sub/__init__.py
///     mypkg/sub/util.py
///     mypkg/unreferenced.py   must NOT appear in the bundle
///     otherpkg/__init__.py    separate trigger, chained not inlined
fn build_tree(root: &Path) -> std::path::PathBuf {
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
    // Not imported from mypkg/__init__.py: a lazy subpackage in the style of
    // scipy.optimize, needing a trigger of its own.
    write(
        &sp.join("mypkg/lazy/__init__.py"),
        "from . import impl_a, impl_b\n",
    );
    write(&sp.join("mypkg/lazy/impl_a.py"), "");
    write(&sp.join("mypkg/lazy/impl_b.py"), "");
    write(&sp.join("otherpkg/__init__.py"), "");
    sp
}

#[test]
fn scan_writes_expected_specs() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());

    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());

    let spec_path = sp.join("mypkg/.cvmfsbundle-__init__.py");
    let spec: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&spec_path).unwrap()).unwrap();
    assert_eq!(spec["name"], "CVMFS_BUNDLE");

    let deps: Vec<String> = spec["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().to_string())
        .collect();
    let base = "/env/lib/python3.12/site-packages/mypkg";
    assert!(deps.contains(&format!("{base}/core.py")));
    assert!(deps.contains(&format!("{base}/sub/__init__.py")));
    assert!(deps.contains(&format!("{base}/sub/util.py")));
    assert!(deps.contains(&format!("{base}/_speed.cpython-312-x86_64-linux-gnu.so")));
    // Not statically reachable or out of scope:
    assert!(!deps.iter().any(|d| d.contains("unreferenced")));
    assert!(!deps.iter().any(|d| d.contains("otherpkg")));
    assert!(!deps.iter().any(|d| d.contains("__init__.py")
        && d.starts_with(base)
        && d == &format!("{base}/__init__.py")));

    // otherpkg has no package-local imports -> empty bundle -> no spec file.
    assert!(!sp.join("otherpkg/.cvmfsbundle-__init__.py").exists());
}

#[test]
fn foreign_specs_are_preserved_and_clean_removes_ours() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());

    let handwritten = sp.join("mypkg/.cvmfsbundle-__init__.py");
    write(
        &handwritten,
        r#"{"name": "CVMFS_BUNDLE", "version": "1.0.0", "encoding": "UTF-8", "dependencies": ["/x"]}"#,
    );

    let out = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let spec: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&handwritten).unwrap()).unwrap();
    assert_eq!(spec["dependencies"].as_array().unwrap().len(), 1);

    // With --force it is replaced, and clean then removes it.
    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", "--force", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(fs::read_to_string(&handwritten)
        .unwrap()
        .contains("generated_by"));

    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["clean", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!handwritten.exists());
}

#[test]
fn eager_subpackages_chain_while_lazy_ones_get_triggers() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());

    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", "--min-files", "1", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());

    // mypkg.sub is eagerly imported by mypkg/__init__.py: its files are in
    // the parent bundle, so a nested trigger would be pure overhead.
    assert!(!sp.join("mypkg/sub/.cvmfsbundle-__init__.py").exists());
    // mypkg.lazy is never imported by the parent: it needs its own trigger.
    let lazy = sp.join("mypkg/lazy/.cvmfsbundle-__init__.py");
    let spec: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&lazy).unwrap()).unwrap();
    let deps: Vec<String> = spec["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().to_string())
        .collect();
    assert!(deps.iter().any(|d| d.ends_with("lazy/impl_a.py")));
    assert!(deps.iter().any(|d| d.ends_with("lazy/impl_b.py")));
}

#[test]
fn pep810_lazy_imports_become_triggers_not_deps() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = tmp.path().join("env/lib/python3.15/site-packages");
    write(
        &sp.join("app/__init__.py"),
        "from app import core, e1, e2, e3\nlazy import app.heavy\nlazy from app import tool\n",
    );
    for m in ["core", "e1", "e2", "e3"] {
        write(&sp.join(format!("app/{m}.py")), "");
    }
    // A lazily-imported subpackage: covered by its own __init__.py trigger.
    write(
        &sp.join("app/heavy/__init__.py"),
        "from . import h1, h2, h3, h4\n",
    );
    for m in ["h1", "h2", "h3", "h4"] {
        write(&sp.join(format!("app/heavy/{m}.py")), "");
    }
    // A lazily-imported plain module: needs a spec of its own since opening
    // tool.py is the first fetch reification performs.
    write(&sp.join("app/tool.py"), "from app import t1, t2, t3, t4\n");
    for m in ["t1", "t2", "t3", "t4"] {
        write(&sp.join(format!("app/{m}.py")), "");
    }

    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());

    // The eager bundle must not prefetch either lazy target...
    let app: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(sp.join("app/.cvmfsbundle-__init__.py")).unwrap())
            .unwrap();
    let deps = app["dependencies"].to_string();
    assert!(!deps.contains("heavy"));
    assert!(!deps.contains("tool.py"));
    // ...while both lazy targets get triggers of their own.
    assert!(sp.join("app/heavy/.cvmfsbundle-__init__.py").exists());
    let tool: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(sp.join("app/.cvmfsbundle-tool.py")).unwrap())
            .unwrap();
    assert!(tool["dependencies"].to_string().contains("t1.py"));
}

#[test]
fn small_bundles_are_skipped() {
    // mypkg resolves to exactly 4 files, the default --min-files threshold.
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());

    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", "--min-files", "5", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!sp.join("mypkg/.cvmfsbundle-__init__.py").exists());
}

#[test]
fn dot_separator_writes_legacy_client_form() {
    let tmp = tempfile::tempdir().unwrap();
    let sp = build_tree(tmp.path());

    let status = Command::new(env!("CARGO_BIN_EXE_cvmfs-filebundle-gen"))
        .args(["scan", "--separator", "dot", tmp.path().to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(sp.join("mypkg/.cvmfsbundle.__init__.py").exists());
}
