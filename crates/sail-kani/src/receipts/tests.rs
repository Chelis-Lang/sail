//! Closure collection, probing and the receipt store (ADR 0189).

use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::closure::{self, Entry, Probe, Refusal, Sources};
use super::store::{self, Blob, Receipt, Store};
use super::{Status, file_sha256};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn directory() -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "sail-kani-receipts-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(path.canonicalize()?)
}

fn write(path: &Path, text: &str) -> Result {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)?;
    Ok(())
}

#[test]
fn dep_info_inputs_include_every_rule_and_escaped_spaces() {
    let info = closure::parse_dep_info(
        "/t/out/a-1.d: src/lib.rs src/with\\ space.rs /abs/gen.rs\n\n\
         src/lib.rs:\nsrc/with\\ space.rs:\n/abs/gen.rs:\n\n\
         # env-dep:CARGO_PKG_NAME=a\n# env-dep:OPTIONAL\n\
         # checksum:blake3=0000000000000000000000000000000000000000000000000000000000000000 file_len:32 src/with\\ space.rs\n",
    );
    let inputs: Vec<&str> = info.inputs.iter().map(String::as_str).collect();
    assert_eq!(inputs, ["/abs/gen.rs", "src/lib.rs", "src/with space.rs"]);
    assert!(info.checksummed.contains("src/with space.rs"));
}

#[test]
fn build_script_declarations_are_parsed_in_both_forms() {
    let script = closure::parse_build_script(
        "cargo:rerun-if-changed=build.rs\ncargo::rerun-if-changed=src/probe.rs\n\
         cargo:rustc-cfg=fast\ncargo:rerun-if-env-changed=X\nnoise\n",
    );
    assert_eq!(script.changed, ["build.rs", "src/probe.rs"]);
    assert_eq!(script.environment, ["X"]);
    assert!(!script.native);
    assert!(closure::parse_build_script("cargo:rustc-link-lib=ssl\n").native);
    assert!(closure::parse_build_script("cargo::rustc-link-search=/usr/lib\n").native);
    for inside in ["build.rs", "src/probe.rs", "./x"] {
        assert!(closure::contained(inside), "{inside}");
    }
    for outside in ["", "/usr/include/x.h", "../other/build.rs", "src/../../x"] {
        assert!(!closure::contained(outside), "{outside}");
    }
}

#[test]
fn probes_observe_content_listings_and_absence() -> Result {
    let root = directory()?;
    let file = root.join("lib.rs");
    write(&file, "fn a() {}\n")?;
    let first = closure::observe(Probe::File, &file);
    assert!(first.starts_with("sha256:"));
    write(&file, "fn b() {}\n")?;
    assert_ne!(closure::observe(Probe::File, &file), first);
    assert_eq!(
        closure::observe(Probe::File, &root.join("missing")),
        closure::ABSENT
    );
    let listing = closure::observe(Probe::Directory, &root);
    // An editor's swap file is not a change; a new module or directory is.
    write(&root.join(".lib.rs.swp"), "x")?;
    write(&root.join("notes.txt"), "x")?;
    assert_eq!(closure::observe(Probe::Directory, &root), listing);
    write(&root.join("extra.rs"), "")?;
    assert_ne!(closure::observe(Probe::Directory, &root), listing);
    std::fs::remove_file(root.join("extra.rs"))?;
    std::fs::create_dir(root.join("extra"))?;
    assert_ne!(closure::observe(Probe::Directory, &root), listing);
    assert_eq!(
        closure::observe(Probe::Directory, &root.join("none")),
        closure::ABSENT
    );
    Ok(())
}

/// A workspace with one package and a kept target holding its dep-info.
struct Fixture {
    root: PathBuf,
    project: PathBuf,
    target: PathBuf,
    cargo_home: PathBuf,
    manifests: Vec<PathBuf>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = directory()?;
        let project = root.join("ws/pkg");
        let target = root.join("target");
        let cargo_home = root.join("home");
        write(&project.join("Cargo.toml"), "[package]\nname = \"pkg\"\n")?;
        write(&project.join("Cargo.lock"), "version = 4\n")?;
        write(&project.join("src/lib.rs"), "mod m;\n")?;
        write(&project.join("src/m.rs"), "pub fn f() {}\n")?;
        let dependency = cargo_home.join("registry/src/index/dep-1.0.0");
        write(
            &dependency.join("Cargo.toml"),
            "[package]\nname = \"dep\"\n",
        )?;
        write(&dependency.join("src/lib.rs"), "pub fn g() {}\n")?;
        write(&dependency.join("build.rs"), "fn main() {}\n")?;
        let unit = target.join("kani/x86_64-unknown-linux-gnu/debug/build");
        write(
            &unit.join("pkg/aaaa/out/pkg-aaaa.d"),
            &format!(
                "{}/pkg/aaaa/out/pkg-aaaa.d: src/lib.rs src/m.rs\n\nsrc/lib.rs:\nsrc/m.rs:\n\
                 # checksum:blake3={1:064x} file_len:7 src/lib.rs\n\
                 # checksum:blake3={1:064x} file_len:14 src/m.rs\n",
                unit.display(),
                0
            ),
        )?;
        write(
            &unit.join("dep/bbbb/out/dep-bbbb.d"),
            &format!(
                "x.d: {0}/src/lib.rs\n\n{0}/src/lib.rs:\n",
                dependency.display()
            ),
        )?;
        let host = target.join("kani/debug/build");
        write(
            &host.join("dep/cccc/out/build_script_build.d"),
            &format!("x.d: {0}/build.rs\n\n{0}/build.rs:\n", dependency.display()),
        )?;
        write(
            &host.join("dep/dddd/run/stdout"),
            "cargo:rerun-if-changed=build.rs\ncargo:rustc-cfg=x\n",
        )?;
        let manifests = vec![project.join("Cargo.toml")];
        Ok(Self {
            root,
            project,
            target,
            cargo_home,
            manifests,
        })
    }

    fn collect(&self, started: SystemTime) -> std::result::Result<Vec<Entry>, Refusal> {
        closure::collect(&Sources {
            target: &self.target,
            project: &self.project,
            cargo_home: &self.cargo_home,
            workspace_root: &self.project,
            manifests: &self.manifests,
            started,
        })
    }

    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3600)
    }
}

fn paths(entries: &[Entry]) -> Vec<String> {
    entries.iter().map(|entry| entry.path.clone()).collect()
}

#[test]
fn closure_binds_inputs_manifests_configuration_and_listings() -> Result {
    let fixture = Fixture::new()?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    let all = paths(&entries);
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let dependency = fixture.cargo_home.join("registry/src/index/dep-1.0.0");
    for expected in [
        fixture.project.join("src/lib.rs"),
        fixture.project.join("src/m.rs"),
        fixture.project.join("Cargo.toml"),
        fixture.project.join("Cargo.lock"),
        fixture.project.join(".cargo/config.toml"),
        fixture.root.join(".cargo/config.toml"),
        fixture.project.join("src"),
        fixture.project.join("src/bin"),
        dependency.join("src/lib.rs"),
        dependency.join("build.rs"),
        dependency.join("Cargo.toml"),
        fixture.cargo_home.join("config.toml"),
    ] {
        assert!(all.contains(&text(&expected)), "{}", expected.display());
    }
    // Registry sources are bound by content, not by directory listing.
    assert!(!all.contains(&text(&dependency.join("src"))));
    // Workspace paths are probed first, so an edit is found quickly.
    assert!(entries[0].path.starts_with(&*text(&fixture.project)));
    let mut memo = BTreeMap::new();
    assert!(closure::current(&entries, &mut memo));
    Ok(())
}

#[test]
fn any_closure_change_is_observed_and_a_revert_is_current_again() -> Result {
    let fixture = Fixture::new()?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    let current = || closure::current(&entries, &mut BTreeMap::new());
    let source = fixture.project.join("src/m.rs");
    write(&source, "pub fn f() { }\n")?;
    assert!(!current());
    write(&source, "pub fn f() {}\n")?;
    assert!(current());
    for created in [
        fixture.project.join(".cargo/config.toml"),
        fixture.root.join(".cargo/config"),
        fixture.project.join("src/other.rs"),
        fixture.project.join("src/bin/tool.rs"),
        fixture.cargo_home.join("config.toml"),
    ] {
        let parent = created.parent().ok_or("no parent")?;
        let existed = parent.exists();
        write(&created, "")?;
        assert!(!current(), "{}", created.display());
        std::fs::remove_file(&created)?;
        if !existed {
            std::fs::remove_dir(parent)?;
        }
        assert!(current(), "{}", created.display());
    }
    write(
        &fixture
            .cargo_home
            .join("registry/src/index/dep-1.0.0/build.rs"),
        "fn main() { }\n",
    )?;
    assert!(!current());
    Ok(())
}

#[test]
fn declared_directory_covers_new_non_rust_inputs() -> Result {
    let fixture = Fixture::new()?;
    let assets = fixture
        .cargo_home
        .join("registry/src/index/dep-1.0.0/assets");
    write(&assets.join("first.txt"), "first")?;
    write(
        &fixture.target.join("kani/debug/build/dep/dddd/run/stdout"),
        "cargo:rerun-if-changed=assets\n",
    )?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    let current = || closure::current(&entries, &mut BTreeMap::new());
    assert!(current());
    write(&assets.join("new.txt"), "new")?;
    assert!(!current());
    std::fs::remove_file(assets.join("new.txt"))?;
    assert!(current());
    let replacement = assets.with_file_name("replacement");
    std::fs::rename(&assets, &replacement)?;
    std::os::unix::fs::symlink(replacement, &assets)?;
    assert!(!current());
    Ok(())
}

#[test]
fn compiler_loaded_native_code_needs_observed_reads() -> Result {
    let fixture = Fixture::new()?;
    write(
        &fixture
            .target
            .join("kani/debug/build/dep/bbbb/out/libdep.so"),
        "",
    )?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("authenticated read closure")
    ));
    Ok(())
}

#[test]
fn stale_build_script_observation_is_ineligible() -> Result {
    let fixture = Fixture::new()?;
    let path = fixture
        .cargo_home
        .join("registry/src/index/dep-1.0.0/asset.txt");
    write(&path, "old")?;
    write(
        &fixture.target.join("kani/debug/build/dep/dddd/run/stdout"),
        "cargo:rerun-if-changed=asset.txt\n",
    )?;
    let before = std::fs::metadata(&path)?.modified()?;
    std::thread::sleep(Duration::from_millis(5));
    write(&path, "new")?;
    std::fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(before)?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("newer than the build-script observation")
    ));
    Ok(())
}

#[test]
fn a_registry_edit_cannot_bind_old_compiler_output_to_fresh_bytes() -> Result {
    let fixture = Fixture::new()?;
    let path = fixture
        .cargo_home
        .join("registry/src/index/dep-1.0.0/src/lib.rs");
    let before = std::fs::metadata(&path)?.modified()?;
    std::thread::sleep(Duration::from_millis(5));
    write(&path, "pub fn rejected() {}\n")?;
    std::fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(before)?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("newer than its dep-info observation")
    ));
    Ok(())
}

#[test]
fn an_input_changed_after_the_run_started_is_never_bound() -> Result {
    let fixture = Fixture::new()?;
    let started = SystemTime::now() - Duration::from_secs(3600);
    assert!(matches!(fixture.collect(started), Err(Refusal::Changed(_))));
    Ok(())
}

#[test]
fn build_scripts_must_declare_inputs_inside_their_package() -> Result {
    let run = |text: &str| -> Result<std::result::Result<Vec<Entry>, Refusal>> {
        let fixture = Fixture::new()?;
        write(
            &fixture.target.join("kani/debug/build/dep/dddd/run/stdout"),
            text,
        )?;
        Ok(fixture.collect(Fixture::later()))
    };
    for text in [
        "cargo:rustc-cfg=x\n",
        "cargo:rerun-if-changed=/usr/include/zlib.h\n",
        "cargo:rerun-if-changed=../elsewhere\n",
        "cargo:rerun-if-changed=build.rs\ncargo:rustc-link-lib=z\n",
        "cargo:rerun-if-changed=build.rs\ncargo:rerun-if-env-changed=HOME\n",
    ] {
        assert!(matches!(run(text)?, Err(Refusal::Ineligible(_))), "{text}");
    }
    assert!(run("cargo::rerun-if-changed=build.rs\n")?.is_ok());
    Ok(())
}

#[test]
fn a_target_without_the_projects_dep_info_is_ineligible() -> Result {
    let fixture = Fixture::new()?;
    std::fs::remove_file(
        fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaa/out/pkg-aaaa.d"),
    )?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(_))
    ));
    Ok(())
}

fn receipt(
    key: &str,
    closure: Vec<Entry>,
    created: u64,
    blobs: &[(String, Vec<u8>)],
) -> Result<Receipt> {
    Ok(Receipt {
        kind: store::KIND.into(),
        version: 1,
        namespace: store::NAMESPACE.into(),
        key: key.into(),
        closure_sha256: store::closure_sha256(&closure)?,
        closure,
        capture: "/old/capture".into(),
        created_unix_ms: created,
        harnesses: vec!["h".into()],
        discovered: Vec::new(),
        files: blobs
            .iter()
            .map(|(name, bytes)| Blob {
                name: name.clone(),
                sha256: store::sha256(bytes),
                bytes: bytes.len() as u64,
            })
            .collect(),
    })
}

fn entry(n: u64) -> Entry {
    Entry {
        probe: Probe::File,
        path: format!("/p/{n}"),
        digest: closure::ABSENT.into(),
    }
}

#[test]
fn store_publishes_verifies_and_keeps_the_newest_receipts() -> Result {
    let parent = directory()?;
    let store = Store::open(&parent)?;
    let key = store::sha256(b"request");
    let blobs = vec![
        ("stdout".to_owned(), b"out".to_vec()),
        ("supervision/records/cbmc-1.json".to_owned(), b"{}".to_vec()),
    ];
    for n in 0..(store::KEPT as u64 + 3) {
        store.publish(&receipt(&key, vec![entry(n)], n, &blobs)?, &blobs)?;
    }
    let found = store.candidates(&key);
    assert_eq!(found.len(), store::KEPT);
    assert_eq!(found[0].1.created_unix_ms, store::KEPT as u64 + 2);
    let entries = std::fs::read_dir(parent.join("receipts/kani-v1").join(&key))?.count();
    assert_eq!(entries, store::KEPT);
    let (directory, newest) = &found[0];
    assert_eq!(Store::blobs(directory, newest)?, blobs);
    // A damaged capture is refused, never replayed.
    std::fs::write(directory.join("blob-0"), b"OUT")?;
    assert!(Store::blobs(directory, newest).is_err());
    // A receipt filed under another key is not this request's.
    let other = store::sha256(b"other");
    std::fs::rename(
        directory,
        parent.join("receipts/kani-v1").join(&key).join(&other),
    )?;
    assert!(
        store
            .candidates(&key)
            .iter()
            .all(|(path, _)| path != directory)
    );
    assert!(store.candidates("not-a-key").is_empty());
    Ok(())
}

#[test]
fn a_shared_or_foreign_store_is_refused() -> Result {
    let parent = directory()?;
    std::fs::set_permissions(&parent, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let error = Store::open(&parent).err().map(|e| e.to_string());
    assert!(error.is_some_and(|e| e.starts_with("warning[SAIL6360]")));
    Ok(())
}

#[test]
fn store_names_are_relative_plain_paths() {
    for good in ["stdout", "supervision/records/cbmc-1.json"] {
        assert!(store::valid_name(good), "{good}");
    }
    for bad in [
        "",
        "/etc/passwd",
        "../x",
        "a/../b",
        "a//b",
        ".hidden",
        "a\nb",
    ] {
        assert!(!store::valid_name(bad), "{bad}");
    }
}

#[test]
fn statuses_serialize_with_their_codes() -> Result {
    let value = serde_json::to_value(Status::not_stored("SAIL6362", "timeout"))?;
    assert_eq!(value["status"], "not_stored");
    assert_eq!(value["code"], "SAIL6362");
    assert!(value.get("replay_refused").is_none());
    assert!(!Status::Off.hit());
    let refused = super::refused_replay(Status::not_stored("SAIL6362", "x"), "damaged".into());
    assert_eq!(serde_json::to_value(refused)?["replay_refused"], "damaged");
    Ok(())
}

#[test]
fn file_digest_streams_whole_files() -> Result {
    let root = directory()?;
    let path = root.join("blob");
    std::fs::write(&path, vec![7_u8; 3 * 1024 * 1024])?;
    assert_eq!(file_sha256(&path)?, store::sha256(&std::fs::read(&path)?));
    Ok(())
}
