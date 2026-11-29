use super::*;

fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("sail-kani-store-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn settings(root: &Path, max_bytes: u64) -> Settings {
    Settings {
        root: root.to_string_lossy().into_owned(),
        namespace: "default".into(),
        tools: "tools".into(),
        max_bytes,
        harness_timeout_ms: None,
    }
}

fn args(list: &[&str]) -> Vec<OsString> {
    list.iter().map(OsString::from).collect()
}

#[test]
fn every_key_input_separates_entries() {
    let base = settings(Path::new("/x"), 1 << 30);
    let argv = args(&["--sat-solver", "cadical", "/t/a.out", "--json-ui"]);
    let one = key(&base, &argv, "g1", "builtin:cadical");
    assert_eq!(one, key(&base, &argv, "g1", "builtin:cadical"));
    assert_ne!(one, key(&base, &argv, "g2", "builtin:cadical"));
    assert_ne!(one, key(&base, &argv, "g1", "builtin:minisat"));
    assert_ne!(
        one,
        key(
            &base,
            &args(&["--sat-solver", "cadical", "/u/a.out", "--json-ui"]),
            "g1",
            "builtin:cadical"
        )
    );
    let mut other = base.clone();
    other.tools = "other".into();
    assert_ne!(one, key(&other, &argv, "g1", "builtin:cadical"));
    let mut other = base.clone();
    other.namespace = "mode".into();
    assert_ne!(one, key(&other, &argv, "g1", "builtin:cadical"));
    // Argument boundaries are part of the key.
    assert_ne!(
        key(&base, &args(&["ab", "c"]), "g", "s"),
        key(&base, &args(&["a", "bc"]), "g", "s")
    );
    // The store's size bound and Kani's timeout only decide replay.
    let mut bounded = base.clone();
    bounded.max_bytes = 1;
    bounded.harness_timeout_ms = Some(5);
    assert_eq!(one, key(&bounded, &argv, "g1", "builtin:cadical"));
}

#[test]
fn solver_identity_names_builtin_and_hashed_external_solvers()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(solver(&args(&["--json-ui"]), None)?, "builtin:default");
    assert_eq!(
        solver(&args(&["--sat-solver", "cadical"]), None)?,
        "builtin:cadical"
    );
    assert!(solver(&args(&["--sat-solver"]), None).is_err());
    assert!(solver(&args(&["--sat-solver", "a", "--sat-solver", "b"]), None).is_err());
    assert!(solver(&args(&["--smt2"]), None).is_err());
    assert!(solver(&args(&["--bitwuzla"]), None).is_err());
    let directory = root("solver");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("kissat"), b"one")?;
    let path = std::env::join_paths([Path::new("/nonexistent"), &directory])?;
    let first = solver(&args(&["--external-sat-solver", "kissat"]), Some(&path))?;
    assert_eq!(first, format!("external:kissat:{}", sha256(b"one")));
    std::fs::write(directory.join("kissat"), b"two")?;
    assert_ne!(
        solver(&args(&["--external-sat-solver", "kissat"]), Some(&path))?,
        first
    );
    assert!(solver(&args(&["--external-sat-solver", "missing"]), Some(&path)).is_err());
    std::fs::remove_dir_all(directory)?;
    Ok(())
}

fn stored(key: &str, stdout: &[u8]) -> Entry {
    entry(
        key.into(),
        10,
        stdout.to_vec(),
        b"warning\n".to_vec(),
        1500,
        64 << 20,
        Memory::Cgroup,
    )
}

#[test]
fn entries_round_trip_and_damage_is_a_miss() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("round");
    let store = Store::open(&settings(&root, 1 << 30))?;
    let key = "a".repeat(64);
    assert_eq!(store.get(&key), None);
    let entry = stored(&key, b"[{\"cProverStatus\": \"failure\"}]\n");
    store.put(&entry)?;
    assert_eq!(store.get(&key).as_ref(), Some(&entry));
    // Another key never reads this entry.
    assert_eq!(store.get(&"b".repeat(64)), None);
    assert_eq!(store.get("../../etc"), None);
    // A changed byte is a miss and the entry is removed.
    let path = store.path(&key);
    let mut bytes = std::fs::read(&path)?;
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&path, &bytes)?;
    assert_eq!(store.get(&key), None);
    assert!(!path.exists());
    // A truncated entry too.
    store.put(&entry)?;
    let bytes = std::fs::read(&path)?;
    std::fs::write(&path, &bytes[..bytes.len() - 3])?;
    assert_eq!(store.get(&key), None);
    // An entry stored under another key name is refused.
    store.put(&entry)?;
    let other = "c".repeat(64);
    std::fs::create_dir_all(store.path(&other).parent().ok_or("shard")?)?;
    std::fs::copy(&path, store.path(&other))?;
    assert_eq!(store.get(&other), None);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn valid_json_resource_header_corruption_is_a_miss() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("header-damage");
    let store = Store::open(&settings(&root, 1 << 30))?;
    let key = "d".repeat(64);
    store.put(&stored(&key, b"complete stdout"))?;
    let path = store.path(&key);
    let mut bytes = std::fs::read(&path)?;
    let original = b"\"peak_bytes\":67108864";
    let changed = b"\"peak_bytes\":16710886";
    let start = bytes
        .windows(original.len())
        .position(|window| window == original)
        .ok_or("missing measured memory header")?;
    bytes[start..start + original.len()].copy_from_slice(changed);
    std::fs::write(&path, bytes)?;
    assert_eq!(store.get(&key), None);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn publication_does_not_wait_on_another_writer() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = root("busy");
    let store = Store::open(&settings(&root, 1 << 30))?;
    let lock = File::create(store.directory.join(LOCK))?;
    lock.lock()?;
    let key = "e".repeat(64);
    let entry = stored(&key, b"complete stdout");
    let result = std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let store = &store;
        let entry = &entry;
        scope.spawn(move || {
            let _ = sender.send(store.put(entry));
        });
        let result = receiver.recv_timeout(Duration::from_secs(2));
        drop(lock);
        result
    })?;
    assert!(result.is_err(), "the writer ignored the busy store");
    assert_eq!(store.get(&key), None);
    store.put(&entry)?;
    assert_eq!(store.get(&key), Some(entry));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn the_store_stays_within_its_bound_least_recently_used_first()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("bound");
    let store = Store::open(&settings(&root, 40_000))?;
    let keys: Vec<String> = (0..6).map(|n| format!("{n:064x}")).collect();
    for (index, key) in keys.iter().enumerate() {
        store.put(&stored(key, &vec![b'x'; 9_000]))?;
        // Keep the first entry in use, so it is the most recently used.
        if index > 0 {
            std::thread::sleep(std::time::Duration::from_millis(15));
            assert!(store.get(&keys[0]).is_some());
        }
    }
    let total: u64 = store.scan().iter().map(|(_, size, _)| size).sum();
    assert!(total <= 40_000, "{total}");
    assert!(store.get(&keys[0]).is_some(), "recently used entry kept");
    assert!(
        store.get(&keys[1]).is_none(),
        "least recently used entry evicted"
    );
    assert!(store.get(&keys[5]).is_some(), "newest entry kept");
    // An entry over a quarter of the bound is not stored.
    assert!(store.put(&stored(&keys[2], &vec![b'x'; 20_000])).is_err());
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn a_store_root_that_is_not_private_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = root("private");
    std::fs::create_dir_all(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))?;
    assert!(Store::open(&settings(&root, 1 << 30)).is_err());
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn a_stored_run_is_replayed_only_within_this_runs_limits() {
    let header = stored(&"a".repeat(64), b"").header;
    assert!(fits(&header, 64 << 20, 10_000, None).is_ok());
    assert!(fits(&header, (64 << 20) - 1, 10_000, None).is_err());
    assert!(fits(&header, 64 << 20, 3_000, None).is_err());
    assert!(fits(&header, 64 << 20, 10_000, Some(3_000)).is_ok());
    assert!(fits(&header, 64 << 20, 10_000, Some(2_999)).is_err());
    assert_eq!(harness_timeout_ms("40m"), Some(2_400_000));
    assert_eq!(harness_timeout_ms("90"), Some(90_000));
    assert_eq!(harness_timeout_ms("2h"), Some(7_200_000));
    assert_eq!(harness_timeout_ms("5s"), Some(5_000));
    assert_eq!(harness_timeout_ms("x"), None);
}
