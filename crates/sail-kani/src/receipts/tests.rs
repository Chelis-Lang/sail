//! Closure collection, probing and the receipt store (ADR 0189).

use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::closure::{self, Entry, Probe, Refusal, Sources};
use super::routes;
use super::store::{self, Blob, Receipt, Store};
use super::{LookupError, Prepared, Status, file_sha256};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn directory() -> Result<PathBuf> {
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

fn fingerprint(target: &Path, unit: &Path, name: &str, digest: u64, deps: &[u64]) -> Result {
    let directory = unit.join("fingerprint");
    let dep_info = directory.join(format!("dep-{name}"));
    let relative = dep_info.strip_prefix(target.join("kani"))?;
    let dependencies: Vec<_> = deps
        .iter()
        .map(|value| serde_json::json!([0, "dep", false, value]))
        .collect();
    write(&dep_info, "")?;
    write(
        &directory.join(name),
        &format!("{:016x}", digest.swap_bytes()),
    )?;
    write(
        &directory.join(format!("{name}.json")),
        &serde_json::json!({
            "deps": dependencies,
            "local": [{"CheckDepInfo": {"dep_info": relative, "checksum": false}}]
        })
        .to_string(),
    )?;
    Ok(())
}

#[test]
fn dep_info_inputs_include_every_rule_and_escaped_spaces() {
    let info = closure::parse_dep_info(
        "/t/out/a-1.d: src/lib.rs src/with\\ space.rs /abs/gen.rs\n\n\
         src/lib.rs:\nsrc/with\\ space.rs:\n/abs/gen.rs:\n\n\
         # env-dep:CARGO_PKG_NAME=a\n# env-dep:OPTIONAL\n",
    );
    let inputs: Vec<&str> = info.inputs.iter().map(String::as_str).collect();
    assert_eq!(inputs, ["/abs/gen.rs", "src/lib.rs", "src/with space.rs"]);
    assert_eq!(
        info.environment
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["CARGO_PKG_NAME", "OPTIONAL"]
    );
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
    members: Vec<String>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = directory()?;
        let project = root.join("ws/pkg");
        let target = root.join("target");
        std::fs::DirBuilder::new().mode(0o700).create(&target)?;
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
        let unit = target.join("kani/x86_64-unknown-linux-gnu/debug/build");
        write(
            &unit.join("pkg/aaaaaaaaaaaaaaaa/fingerprint/invoked.timestamp"),
            "",
        )?;
        write(
            &unit.join("pkg/aaaaaaaaaaaaaaaa/out/pkg-aaaa.d"),
            "pkg-aaaa.d: src/lib.rs src/m.rs\n\nsrc/lib.rs:\nsrc/m.rs:\n",
        )?;
        write(
            &unit.join("dep/bbbbbbbbbbbbbbbb/fingerprint/invoked.timestamp"),
            "",
        )?;
        write(
            &unit.join("dep/bbbbbbbbbbbbbbbb/out/dep-bbbb.d"),
            &format!(
                "x.d: {0}/src/lib.rs\n\n{0}/src/lib.rs:\n",
                dependency.display()
            ),
        )?;
        fingerprint(
            &target,
            &unit.join("pkg/aaaaaaaaaaaaaaaa"),
            "bin-pkg",
            1,
            &[2],
        )?;
        fingerprint(
            &target,
            &unit.join("dep/bbbbbbbbbbbbbbbb"),
            "lib-dep",
            2,
            &[],
        )?;
        let manifests = vec![project.join("Cargo.toml")];
        Ok(Self {
            root,
            project,
            target,
            cargo_home,
            manifests,
            members: vec!["pkg".into()],
        })
    }

    fn collect(&self, started: SystemTime) -> std::result::Result<Vec<Entry>, Refusal> {
        closure::collect(&Sources {
            target: &self.target,
            project: &self.project,
            cargo_home: &self.cargo_home,
            workspace_root: &self.project,
            manifests: &self.manifests,
            members: &self.members,
            discovered: &[self.target.join(
                "kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/out/pkg-aaaa.kani-metadata.json",
            )],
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
    Ok(())
}

#[test]
fn a_directory_link_cannot_reuse_a_recorded_listing() -> Result {
    let root = directory()?;
    let assets = root.join("assets");
    write(&assets.join("file.rs"), "")?;
    let original = closure::observe(Probe::Directory, &assets);
    let replacement = assets.with_file_name("replacement");
    std::fs::rename(&assets, &replacement)?;
    std::os::unix::fs::symlink(replacement, &assets)?;
    assert_ne!(closure::observe(Probe::Directory, &assets), original);
    Ok(())
}

#[test]
fn compiler_loaded_native_code_needs_observed_reads() -> Result {
    let fixture = Fixture::new()?;
    write(
        &fixture
            .target
            .join("kani/debug/build/dep/bbbbbbbbbbbbbbbb/out/libdep.so"),
        "",
    )?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("authenticated read closure")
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
fn a_restored_mtime_invalidates_only_its_owned_fingerprint() -> Result {
    let fixture = Fixture::new()?;
    let project = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/fingerprint");
    let dependency = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build/dep/bbbbbbbbbbbbbbbb/fingerprint");
    let source = fixture.project.join("src/lib.rs");
    let before = std::fs::metadata(&source)?.modified()?;
    std::thread::sleep(Duration::from_millis(5));
    write(&source, "mod n;\n")?;
    std::fs::File::options()
        .write(true)
        .open(&source)?
        .set_modified(before)?;
    closure::invalidate_stale(&fixture.target, &fixture.project)?;
    assert!(!project.exists());
    assert!(dependency.exists());
    closure::invalidate_stale(&fixture.target, &fixture.project)?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(_))
    ));
    Ok(())
}

#[test]
fn private_target_can_have_group_writable_cargo_descendants() -> Result {
    let fixture = Fixture::new()?;
    let kani = fixture.target.join("kani");
    let unit = kani.join("x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa");
    let fingerprint = unit.join("fingerprint");
    // Reproduce umask 0002 without changing the process-wide test umask.
    for directory in fingerprint
        .ancestors()
        .take_while(|path| *path != fixture.target)
    {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o775))?;
    }
    for entry in std::fs::read_dir(&fingerprint)? {
        std::fs::set_permissions(entry?.path(), std::fs::Permissions::from_mode(0o664))?;
    }
    assert!(fixture.collect(Fixture::later()).is_ok());
    let source = fixture.project.join("src/lib.rs");
    let before = std::fs::metadata(&source)?.modified()?;
    std::thread::sleep(Duration::from_millis(5));
    write(&source, "mod n;\n")?;
    std::fs::File::options()
        .write(true)
        .open(&source)?
        .set_modified(before)?;
    closure::invalidate_stale(&fixture.target, &fixture.project)?;
    assert!(!fingerprint.exists());

    std::fs::set_permissions(&fixture.target, std::fs::Permissions::from_mode(0o770))?;
    assert!(closure::invalidate_stale(&fixture.target, &fixture.project).is_err());
    Ok(())
}

#[test]
fn redirected_kani_directory_is_refused_without_touching_the_outside_fingerprint() -> Result {
    let fixture = Fixture::new()?;
    let kani = fixture.target.join("kani");
    let redirected = fixture.root.join("redirected");
    std::fs::rename(&kani, &redirected)?;
    std::os::unix::fs::symlink(&redirected, &kani)?;
    let unit = redirected.join("x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa");
    let fingerprint = unit.join("fingerprint/invoked.timestamp");
    let source = fixture.project.join("src/lib.rs");
    let before = std::fs::metadata(&source)?.modified()?;
    std::thread::sleep(Duration::from_millis(5));
    write(&source, "mod n;\n")?;
    std::fs::File::options()
        .write(true)
        .open(&source)?
        .set_modified(before)?;

    let refusal = closure::invalidate_stale(&fixture.target, &fixture.project);
    assert!(fingerprint.is_file(), "outside fingerprint must survive");
    assert!(refusal.is_err());
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("expected an owned directory")
    ));
    Ok(())
}

#[test]
fn fingerprint_cleanup_refuses_nonregular_entries_before_removing_files() -> Result {
    let fixture = Fixture::new()?;
    let fingerprint = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/fingerprint");
    let source = fixture.project.join("src/lib.rs");
    let before = std::fs::metadata(&source)?.modified()?;
    let outside = fixture.root.join("outside");
    write(&outside, "keep\n")?;
    std::os::unix::fs::symlink(&outside, fingerprint.join("redirect"))?;
    std::thread::sleep(Duration::from_millis(5));
    write(&source, "mod n;\n")?;
    std::fs::File::options()
        .write(true)
        .open(&source)?
        .set_modified(before)?;

    assert!(closure::invalidate_stale(&fixture.target, &fixture.project).is_err());
    assert!(fingerprint.join("invoked.timestamp").is_file());
    assert_eq!(std::fs::read_to_string(outside)?, "keep\n");
    Ok(())
}

#[test]
fn a_receipt_hit_after_revert_leaves_cargo_dirty_for_the_next_live_run() -> Result {
    let fixture = Fixture::new()?;
    let store = Store::open(&fixture.root)?;
    let key = store::sha256(b"restored-mtime request");
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|error| format!("{error:?}"))?;
    let blobs = [solver_capture(&[])?];
    store.publish(&receipt(&key, entries, 1, &blobs)?, &blobs)?;
    let prepared = Prepared {
        store: &store,
        key,
        started: SystemTime::now(),
        target: fixture.target.clone(),
        workspace_root: fixture.project.clone(),
        manifests: fixture.manifests.clone(),
        members: fixture.members.clone(),
        stage: fixture.root.clone(),
        tool_path: String::new(),
    };
    let source = fixture.project.join("src/lib.rs");
    let original = std::fs::read_to_string(&source)?;
    let original_mtime = std::fs::metadata(&source)?.modified()?;
    let unit = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa");
    let fingerprint = unit.join("fingerprint");
    let stamp = fingerprint.join("invoked.timestamp");

    write(&source, "mod n;\n")?;
    // Model the live run of the edited source. The kept unit now describes
    // the edit, while the original receipt still describes the older source.
    write(&stamp, "")?;
    write(&unit.join("out/pkg-aaaa.d"), "pkg-aaaa.d: src/lib.rs\n")?;
    assert!(matches!(prepared.lookup(), Ok(None)));
    std::thread::sleep(Duration::from_millis(5));
    write(&source, &original)?;
    std::fs::File::options()
        .write(true)
        .open(&source)?
        .set_modified(original_mtime)?;
    assert!(fingerprint.exists());

    assert!(matches!(prepared.lookup(), Ok(Some(_))));
    assert!(!fingerprint.exists(), "a later live run needs to rebuild");
    assert!(
        fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/dep/bbbbbbbbbbbbbbbb/fingerprint")
            .exists()
    );

    // A matching receipt cannot bypass an unrepairable target.
    std::fs::create_dir(&fingerprint)?;
    let live = crate::execution::refresh_for_live(Some(&prepared));
    assert!(matches!(live, Err(error) if error.to_string().contains("error[SAIL6304]")));
    assert!(matches!(prepared.lookup(), Err(LookupError::Target(_))));
    Ok(())
}

#[test]
fn unrelated_selections_of_the_observed_package_cannot_authorize_or_block_storage() -> Result {
    let fixture = Fixture::new()?;
    write(
        &fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/cccccccccccccccc/out/pkg-cccc.d"),
        "pkg-cccc.d: src/obsolete.rs\n",
    )?;
    assert!(fixture.collect(Fixture::later()).is_ok());
    std::fs::remove_file(
        fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/out/pkg-aaaa.d"),
    )?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(_))
    ));
    Ok(())
}

#[test]
fn selected_binary_binds_its_same_package_library_and_ignores_old_units() -> Result {
    let fixture = Fixture::new()?;
    let base = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg");
    let source = fixture.project.join("src/private.rs");
    write(&source, "fn private() {}\n")?;
    let sibling = base.join("cccccccccccccccc");
    write(&sibling.join("fingerprint/invoked.timestamp"), "")?;
    write(
        &sibling.join("out/pkg-cccc.d"),
        "pkg-cccc.d: src/private.rs\n",
    )?;
    fingerprint(&fixture.target, &sibling, "lib-pkg", 3, &[])?;
    fingerprint(
        &fixture.target,
        &base.join("aaaaaaaaaaaaaaaa"),
        "bin-pkg",
        1,
        &[2, 3],
    )?;

    let older = base.join("dddddddddddddddd");
    write(&older.join("fingerprint/invoked.timestamp"), "")?;
    write(
        &older.join("out/pkg-dddd.d"),
        "pkg-dddd.d: src/removed.rs\n",
    )?;
    fingerprint(&fixture.target, &older, "lib-pkg", 4, &[])?;

    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    assert!(paths(&entries).contains(&source.display().to_string()));
    write(&source, "fn changed() {}\n")?;
    assert!(!closure::current(&entries, &mut BTreeMap::new()));
    std::fs::remove_file(sibling.join("fingerprint/lib-pkg"))?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(_))
    ));
    Ok(())
}

#[test]
fn launch_scoped_environment_reads_are_not_receiptable() -> Result {
    let fixture = Fixture::new()?;
    let dep_info = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/out/pkg-aaaa.d");
    for name in ["HOME", "TMPDIR", "PATH", "UNBOUND"] {
        write(
            &dep_info,
            &format!("pkg-aaaa.d: src/lib.rs\n# env-dep:{name}\n"),
        )?;
        assert!(matches!(
            fixture.collect(Fixture::later()),
            Err(Refusal::Ineligible(reason)) if reason.contains(name)
        ));
    }
    write(
        &dep_info,
        "pkg-aaaa.d: src/lib.rs\n# env-dep:CARGO_PKG_NAME=pkg\n",
    )?;
    assert!(fixture.collect(Fixture::later()).is_ok());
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
fn a_build_script_declaration_cannot_authorize_unobserved_reads() -> Result {
    for (path, text) in [
        ("run/stdout", "cargo:rerun-if-changed=assets\n"),
        (
            "out/build_script_build.d",
            "build_script_build.d: build.rs\n",
        ),
    ] {
        let fixture = Fixture::new()?;
        write(
            &fixture
                .target
                .join("kani/debug/build/dep/bbbbbbbbbbbbbbbb")
                .join(path),
            text,
        )?;
        assert!(matches!(
            fixture.collect(Fixture::later()),
            Err(Refusal::Ineligible(reason)) if reason.contains("custom build script has no authenticated read closure")
        ));
    }
    Ok(())
}

#[test]
fn a_target_without_the_projects_dep_info_is_ineligible() -> Result {
    let fixture = Fixture::new()?;
    std::fs::remove_file(
        fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/out/pkg-aaaa.d"),
    )?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(_))
    ));
    Ok(())
}

fn solver_capture(args: &[&str]) -> Result<(String, Vec<u8>)> {
    let mut framed = Vec::new();
    for arg in args {
        framed.extend_from_slice(arg.as_bytes());
        framed.push(0);
    }
    let record = crate::supervise::Record {
        kind: crate::supervise::RECORD_KIND.into(),
        version: 1,
        tool: "cbmc".into(),
        pid: 1,
        argv: args.iter().map(|arg| (*arg).to_owned()).collect(),
        argv_sha256: store::sha256(&framed),
        supervised: true,
        finished: true,
        ..crate::supervise::Record::default()
    };
    Ok((
        "supervision/records/cbmc-1.json".into(),
        serde_json::to_vec(&record)?,
    ))
}

#[test]
fn opaque_cbmc_arguments_in_any_kani_manifest_scope_refuse_a_receipt() -> Result {
    let fixture = Fixture::new()?;
    let manifest = fixture.project.join("Cargo.toml");
    for table in [
        "kani.flags",
        "package.metadata.kani.flags",
        "workspace.metadata.kani.flags",
    ] {
        write(
            &manifest,
            &format!("[{table}]\ncbmc-args = [\"--json-ui\"]\n"),
        )?;
        assert!(super::manifest_allows_receipt(&manifest).is_err());
    }
    write(&manifest, "[kani.flags]\nsolver = \"cadical\"\n")?;
    assert!(super::manifest_allows_receipt(&manifest).is_ok());
    Ok(())
}

#[test]
fn receipts_require_the_pinned_effective_cbmc_route() -> Result {
    let default = solver_capture(&["program.out"])?;
    let cadical = solver_capture(&["--sat-solver", "cadical", "program.out"])?;
    assert!(!routes::validate(&[default, cadical])?);
    let kissat = solver_capture(&["--external-sat-solver", "kissat"])?;
    assert!(routes::validate(std::slice::from_ref(&kissat))?);
    assert!(routes::validate_bundle(&[kissat], Path::new("/stage"), "/tool-path").is_err());
    for args in [
        &["--external-sat-solver", "cadical"][..],
        &["--external-sat-solver", "/other/kissat"],
        &["--external-sat-solver=kissat"],
        &["--external-sat-solver", "kissat", "--sat-solver", "cadical"],
        &["--smt2"],
        &["--cprover-smt2"],
        &["-external-sat-solver", "kissat"],
        &["-sat-solver", "cadical"],
    ] {
        assert!(routes::validate(&[solver_capture(args)?]).is_err());
    }
    assert!(routes::validate(&[]).is_err());
    Ok(())
}

pub(super) fn receipt(
    key: &str,
    closure: Vec<Entry>,
    created: u64,
    blobs: &[(String, Vec<u8>)],
) -> Result<Receipt> {
    Ok(Receipt {
        kind: store::KIND.into(),
        version: store::VERSION,
        namespace: store::NAMESPACE.into(),
        key: key.into(),
        closure_sha256: store::closure_sha256(&closure)?,
        closure,
        capture: "/old/capture".into(),
        created_unix_ms: created,
        harnesses: vec![crate::HarnessId {
            name: "h".into(),
            crate_name: "pkg".into(),
        }],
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
    // An older receipt never binds an effective solver route.
    let mut legacy = receipt(&key, vec![entry(100)], 100, &blobs)?;
    legacy.version = 1;
    store.publish(&legacy, &blobs)?;
    assert!(
        store
            .candidates(&key)
            .iter()
            .all(|(_, receipt)| receipt.version == store::VERSION)
    );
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

#[test]
fn a_prefetched_digest_is_used_once_then_files_are_hashed_again() -> Result {
    let root = directory()?;
    let path = root.join("supervisor");
    std::fs::write(&path, vec![3_u8; 2 * 1024 * 1024 + 17])?;
    let expected = store::sha256(&std::fs::read(&path)?);
    super::prefetch_file_sha256(&path);
    assert_eq!(file_sha256(&path)?, expected);
    // Taken once: a later key hashes the file as it is then.
    std::fs::write(&path, b"replaced")?;
    assert_eq!(file_sha256(&path)?, store::sha256(b"replaced"));
    // A missing file is still an error, prefetched or not.
    std::fs::remove_file(&path)?;
    super::prefetch_file_sha256(&path);
    assert!(file_sha256(&path).is_err());
    assert!(file_sha256(&path).is_err());
    Ok(())
}

/// A member unit beside the harness unit: its own fingerprint, invocation
/// and dep-info naming `inputs`.
fn member_unit(
    fixture: &Fixture,
    package: &str,
    hash: &str,
    fingerprint_name: &str,
    digest: u64,
    inputs: &[&Path],
) -> Result<PathBuf> {
    let unit = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build")
        .join(package)
        .join(hash);
    write(&unit.join("fingerprint/invoked.timestamp"), "")?;
    let names: Vec<String> = inputs
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    write(
        &unit.join(format!("out/{package}-{}.d", &hash[..4])),
        &format!("x.d: {}\n", names.join(" ")),
    )?;
    fingerprint(&fixture.target, &unit, fingerprint_name, digest, &[])?;
    Ok(unit)
}

#[test]
fn a_harness_less_binary_of_the_package_is_bound() -> Result {
    let fixture = Fixture::new()?;
    let tool = fixture.project.join("src/bin/tool.rs");
    write(&tool, "fn main() {}\n")?;
    member_unit(&fixture, "pkg", "eeeeeeeeeeeeeeee", "bin-tool", 5, &[&tool])?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    assert!(paths(&entries).contains(&tool.display().to_string()));
    let current = || closure::current(&entries, &mut BTreeMap::new());
    assert!(current());
    for edit in [
        // A new harness in a target that had none.
        "fn main() {}\n#[kani::proof]\nfn bad() { assert!(false) }\n",
        // A compile error in a target with no harness.
        "fn main() { missing() }\n",
    ] {
        write(&tool, edit)?;
        assert!(!current(), "{edit}");
    }
    write(&tool, "fn main() {}\n")?;
    assert!(current());
    Ok(())
}

#[test]
fn a_harness_less_workspace_member_is_bound() -> Result {
    let mut fixture = Fixture::new()?;
    let other = fixture.root.join("ws/other");
    write(
        &other.join("Cargo.toml"),
        "[package]\nname = \"other-crate\"\n",
    )?;
    let source = other.join("src/lib.rs");
    write(&source, "pub fn o() {}\n")?;
    fixture.manifests.push(other.join("Cargo.toml"));
    fixture.members.push("other-crate".into());
    // Cargo's build directory may use the crate name of a hyphenated package.
    member_unit(
        &fixture,
        "other_crate",
        "ffffffffffffffff",
        "lib-other_crate",
        6,
        &[&source],
    )?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    assert!(paths(&entries).contains(&source.display().to_string()));
    write(&source, "pub fn o() { }\n")?;
    assert!(!closure::current(&entries, &mut BTreeMap::new()));
    Ok(())
}

#[test]
fn a_non_member_unit_is_bound_only_when_a_member_reaches_it() -> Result {
    let fixture = Fixture::new()?;
    let unrelated = fixture.root.join("elsewhere/lib.rs");
    write(&unrelated, "pub fn u() {}\n")?;
    member_unit(
        &fixture,
        "stranger",
        "1111111111111111",
        "lib-stranger",
        7,
        &[&unrelated],
    )?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    assert!(!paths(&entries).contains(&unrelated.display().to_string()));
    Ok(())
}

#[test]
fn a_stale_member_unit_is_left_out_and_an_unprovable_one_refuses() -> Result {
    let fixture = Fixture::new()?;
    let old = fixture.project.join("src/bin/old.rs");
    write(&old, "fn main() {}\n")?;
    let unit = member_unit(&fixture, "pkg", "2222222222222222", "bin-old", 8, &[&old])?;
    let stamp = std::fs::metadata(unit.join("fingerprint/invoked.timestamp"))?.modified()?;
    std::thread::sleep(Duration::from_millis(20));
    // Edited after its last build, before this run: the run rebuilt it if it
    // used it, so this old unit describes nothing the run read.
    write(&old, "fn main() { }\n")?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    assert!(!paths(&entries).contains(&old.display().to_string()));
    // Changed with its modification time put back: Cargo would treat the
    // unit as fresh, but its dep-info no longer describes the file.
    std::fs::File::options()
        .write(true)
        .open(&old)?
        .set_modified(stamp - Duration::from_secs(1))?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("without a newer modification time")
    ));
    // A change during the run cannot be placed before Cargo's check.
    assert!(matches!(
        fixture.collect(SystemTime::now() - Duration::from_secs(3600)),
        Err(Refusal::Changed(_))
    ));
    Ok(())
}

#[test]
fn a_harness_unit_outside_the_member_build_directories_refuses() -> Result {
    let mut fixture = Fixture::new()?;
    fixture.members = vec!["renamed".into()];
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("workspace member")
    ));
    Ok(())
}

#[test]
fn a_cargo_configuration_include_refuses_a_receipt() -> Result {
    let fixture = Fixture::new()?;
    let config = fixture.project.join(".cargo/config.toml");
    write(&config, "[build]\njobs = 1\n")?;
    assert!(fixture.collect(Fixture::later()).is_ok());
    write(&config, "include = [\"kani-flags.toml\"]\n")?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("includes other files")
    ));
    write(&config, "include = [\n")?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(_))
    ));
    Ok(())
}

#[test]
fn a_module_outside_every_package_binds_its_alternatives() -> Result {
    let fixture = Fixture::new()?;
    let shared = fixture.root.join("shared");
    let util = shared.join("util.rs");
    write(&util, "mod inner;\n")?;
    write(&shared.join("inner.rs"), "\n")?;
    // The compiler read them before its observation.
    write(
        &fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/fingerprint/invoked.timestamp"),
        "",
    )?;
    write(
        &fixture
            .target
            .join("kani/x86_64-unknown-linux-gnu/debug/build/pkg/aaaaaaaaaaaaaaaa/out/pkg-aaaa.d"),
        &format!(
            "pkg-aaaa.d: src/lib.rs src/m.rs {0} {1}\n",
            util.display(),
            shared.join("inner.rs").display()
        ),
    )?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    let current = || closure::current(&entries, &mut BTreeMap::new());
    assert!(current());
    // `inner/mod.rs` makes `mod inner;` ambiguous for rustc.
    write(&shared.join("inner/mod.rs"), "\n")?;
    assert!(!current());
    Ok(())
}

/// A keyed request under `root` whose one receipt is current and holds a
/// pinned solver route and `blobs`, for the execution layer's replay
/// fallback tests.
pub(crate) fn current_receipt<'s>(
    store: &'s Store,
    root: &Path,
    blobs: &[(String, Vec<u8>)],
) -> Result<Prepared<'s>> {
    let target = root.join("target");
    std::fs::DirBuilder::new().mode(0o700).create(&target)?;
    let key = store::sha256(root.display().to_string().as_bytes());
    let mut blobs = blobs.to_vec();
    blobs.push(solver_capture(&[])?);
    let absent = root.join("absent");
    let closure = vec![Entry {
        probe: Probe::File,
        path: absent.display().to_string(),
        digest: closure::ABSENT.into(),
    }];
    store.publish(&receipt(&key, closure, 1, &blobs)?, &blobs)?;
    Ok(Prepared {
        store,
        key,
        started: SystemTime::now(),
        target,
        workspace_root: root.to_path_buf(),
        manifests: Vec::new(),
        members: Vec::new(),
        stage: root.to_path_buf(),
        tool_path: String::new(),
    })
}

#[test]
fn a_member_unit_stale_only_through_an_immutable_source_refuses() -> Result {
    let fixture = Fixture::new()?;
    let tool = fixture.project.join("src/bin/tool.rs");
    write(&tool, "fn main() {}\n")?;
    // A registry crate only the harness-less binary uses.
    let only = fixture.cargo_home.join("registry/src/index/only-1.0.0");
    write(&only.join("Cargo.toml"), "[package]\nname = \"only\"\n")?;
    let source = only.join("src/lib.rs");
    write(&source, "pub fn o() {}\n")?;
    let build = fixture
        .target
        .join("kani/x86_64-unknown-linux-gnu/debug/build");
    let dependency = build.join("only/3333333333333333");
    write(&dependency.join("fingerprint/invoked.timestamp"), "")?;
    write(
        &dependency.join("out/only-3333.d"),
        &format!("x.d: {}\n", source.display()),
    )?;
    fingerprint(&fixture.target, &dependency, "lib-only", 9, &[])?;
    let binary = build.join("pkg/4444444444444444");
    write(&binary.join("fingerprint/invoked.timestamp"), "")?;
    write(
        &binary.join("out/pkg-4444.d"),
        &format!("x.d: {}\n", tool.display()),
    )?;
    fingerprint(&fixture.target, &binary, "bin-tool", 10, &[9])?;
    let entries = fixture
        .collect(Fixture::later())
        .map_err(|e| format!("{e:?}"))?;
    assert!(paths(&entries).contains(&tool.display().to_string()));
    std::thread::sleep(Duration::from_millis(20));
    // Re-extracted or re-vendored with the same bytes: Cargo does not check
    // a registry source by time, so it still builds the binary with the old
    // unit, and the binary's sources must not drop out of the closure.
    write(&source, "pub fn o() {}\n")?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("may not check it by modification time")
    ));
    Ok(())
}

#[test]
fn a_checksummed_member_unit_with_a_newer_input_refuses() -> Result {
    let fixture = Fixture::new()?;
    let tool = fixture.project.join("src/bin/tool.rs");
    write(&tool, "fn main() {}\n")?;
    let unit = member_unit(
        &fixture,
        "pkg",
        "5555555555555555",
        "bin-tool",
        11,
        &[&tool],
    )?;
    let json = unit.join("fingerprint/bin-tool.json");
    let text = std::fs::read_to_string(&json)?.replace("\"checksum\":false", "\"checksum\":true");
    write(&json, &text)?;
    assert!(
        paths(
            &fixture
                .collect(Fixture::later())
                .map_err(|e| format!("{e:?}"))?
        )
        .contains(&tool.display().to_string())
    );
    std::thread::sleep(Duration::from_millis(20));
    // Touched with the same bytes: Cargo's checksum keeps the unit fresh.
    write(&tool, "fn main() {}\n")?;
    assert!(matches!(
        fixture.collect(Fixture::later()),
        Err(Refusal::Ineligible(reason)) if reason.contains("may not check it by modification time")
    ));
    Ok(())
}
