//! Signed transport for an exact local Kani receipt (ADR 0190).

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::store::{
    KIND, MAX_BLOBS, NAMESPACE, Receipt, Store, VERSION, closure_sha256, sha256, valid_name,
};

const MAGIC: &[u8] = b"sail-kani-ci-receipt\0\x01";
const MAX_BUNDLE: u64 = 64 * 1024 * 1024;
pub(super) const MAX_HEADER: usize = 4 * 1024 * 1024;
const MAX_KEY: u64 = 4096;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

type Blobs = Vec<(String, Vec<u8>)>;

#[derive(Debug)]
pub(super) struct Configuration {
    bundle: Option<OsString>,
    public_key: Option<OsString>,
    scope: Option<OsString>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    scope: String,
    receipt: Receipt,
}

pub(super) struct Candidate {
    pub(super) receipt: Receipt,
    pub(super) blobs: Blobs,
    pub(super) signer: String,
}

fn io(error: &std::io::Error) -> String {
    error.to_string()
}

fn read(path: &Path, maximum: u64, key_permissions: Option<u32>) -> Result<Vec<u8>, String> {
    use rustix::fs::{Mode, OFlags, open};
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("{}: {error}", path.display()))?,
    );
    let metadata = file.metadata().map_err(|error| io(&error))?;
    if !metadata.is_file()
        || metadata.len() > maximum
        || key_permissions.is_some_and(|mask| {
            metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & mask != 0
        })
    {
        return Err(format!(
            "{} is not an admissible regular file",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(maximum + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io(&error))?;
    if bytes.len() as u64 != metadata.len() {
        return Err(format!("{} changed size during read", path.display()));
    }
    Ok(bytes)
}

fn key(bytes: &[u8], tag: &str) -> Option<[u8; 32]> {
    let mut fields = std::str::from_utf8(bytes).ok()?.split_whitespace();
    (fields.next()? == tag).then_some(())?;
    let value = fields.next()?;
    if !value.is_ascii() || value.len() != 64 || fields.next().is_some() {
        return None;
    }
    let mut decoded = [0; 32];
    for (position, byte) in decoded.iter_mut().enumerate() {
        let start = position * 2;
        *byte = u8::from_str_radix(&value[start..start + 2], 16).ok()?;
    }
    Some(decoded)
}

fn scope_valid(scope: &str) -> bool {
    !scope.is_empty() && scope.len() <= 256 && !scope.chars().any(char::is_control)
}

fn signer(public: &VerifyingKey) -> String {
    sha256(public.as_bytes()).chars().take(16).collect()
}

fn header_valid(header: &Header) -> Result<(), String> {
    let receipt = &header.receipt;
    let mut names = BTreeSet::new();
    if !scope_valid(&header.scope)
        || receipt.kind != KIND
        || receipt.version != VERSION
        || receipt.namespace != NAMESPACE
        || !super::store::hex(&receipt.key)
        || closure_sha256(&receipt.closure)? != receipt.closure_sha256
        || receipt.harnesses.is_empty()
        || receipt.files.is_empty()
        || receipt.files.len() > MAX_BLOBS
        || !receipt.files.iter().all(|blob| {
            valid_name(&blob.name)
                && names.insert(&blob.name)
                && super::store::hex(&blob.sha256)
                && blob.bytes <= MAX_BUNDLE
        })
    {
        return Err("invalid signed receipt header".into());
    }
    Ok(())
}

impl Configuration {
    pub(super) fn environment() -> Option<Self> {
        let bundle = std::env::var_os("SAIL_KANI_CI_BUNDLE");
        let public_key = std::env::var_os("SAIL_KANI_CI_PUBLIC_KEY");
        let scope = std::env::var_os("SAIL_KANI_CI_SCOPE");
        (bundle.is_some() || public_key.is_some() || scope.is_some()).then_some(Self {
            bundle,
            public_key,
            scope,
        })
    }

    pub(super) fn candidate(&self, request: &str) -> Result<Candidate, String> {
        let (Some(bundle), Some(public_key), Some(scope)) = (
            self.bundle.as_ref(),
            self.public_key.as_ref(),
            self.scope.as_ref().and_then(|scope| scope.to_str()),
        ) else {
            return Err("SAIL6370: set the Kani CI bundle, public key and scope together".into());
        };
        if !scope_valid(scope) {
            return Err("SAIL6370: invalid Kani CI scope".into());
        }
        let bytes = read(Path::new(public_key), MAX_KEY, Some(0o022))
            .map_err(|error| format!("SAIL6370: {error}"))?;
        let public_key = key(&bytes, "sail-ed25519-public-v1")
            .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
            .filter(|key| !key.is_weak())
            .ok_or("SAIL6370: invalid Kani CI public key")?;
        let bytes = read(Path::new(bundle), MAX_BUNDLE, None)
            .map_err(|error| format!("SAIL6371: {error}"))?;
        unpack(&bytes, &public_key, scope, request)
    }
}

fn unpack(
    bytes: &[u8],
    public: &VerifyingKey,
    scope: &str,
    request: &str,
) -> Result<Candidate, String> {
    let malformed = || "SAIL6371: incomplete or oversized Kani CI frame".to_owned();
    let prefix = MAGIC.len() + 4;
    let length = bytes
        .strip_prefix(MAGIC)
        .and_then(|bytes| bytes.first_chunk::<4>())
        .map(|length| u32::from_be_bytes(*length) as usize)
        .filter(|&length| length <= MAX_HEADER)
        .ok_or_else(malformed)?;
    let end = prefix + length;
    let signed = bytes.get(..end).ok_or_else(malformed)?;
    let signature = bytes.get(end..end + 64).ok_or_else(malformed)?;
    let signature = Signature::from_slice(signature).map_err(|_| malformed())?;
    public
        .verify_strict(signed, &signature)
        .map_err(|_| "SAIL6371: Kani CI signature verification failed")?;
    let header: Header =
        serde_json::from_slice(&signed[prefix..]).map_err(|error| format!("SAIL6371: {error}"))?;
    header_valid(&header).map_err(|error| format!("SAIL6371: {error}"))?;
    if header.scope != scope || header.receipt.key != request {
        return Err("SAIL6372: Kani CI scope or exact request differs".into());
    }

    let mut payload = &bytes[end + 64..];
    let mut blobs = Vec::new();
    for blob in &header.receipt.files {
        let length = usize::try_from(blob.bytes).map_err(|_| malformed())?;
        let (content, remaining) = payload.split_at_checked(length).ok_or_else(malformed)?;
        if sha256(content) != blob.sha256 {
            return Err(format!(
                "SAIL6371: Kani CI capture {} is damaged",
                blob.name
            ));
        }
        blobs.push((blob.name.clone(), content.to_vec()));
        payload = remaining;
    }
    if !payload.is_empty() {
        return Err("SAIL6371: trailing bytes in Kani CI bundle".into());
    }
    super::routes::validate(&blobs)
        .map_err(|error| format!("SAIL6371: Kani CI solver route: {error}"))?;
    Ok(Candidate {
        receipt: header.receipt,
        blobs,
        signer: signer(public),
    })
}

pub(super) fn pack(
    receipt: Receipt,
    directory: &Path,
    scope: &str,
    secret: &Path,
    destination: &Path,
) -> Result<String, String> {
    let header = Header {
        scope: scope.to_owned(),
        receipt,
    };
    header_valid(&header)?;
    let document = serde_json::to_vec(&header).map_err(|error| error.to_string())?;
    if document.len() > MAX_HEADER
        || header
            .receipt
            .files
            .iter()
            .map(|blob| blob.bytes)
            .sum::<u64>()
            + (MAGIC.len() + 4 + document.len() + 64) as u64
            > MAX_BUNDLE
    {
        return Err("Kani CI bundle exceeds its limit".into());
    }
    let blobs = Store::blobs(directory, &header.receipt)?;
    super::routes::validate(&blobs).map_err(|error| format!("Kani CI solver route: {error}"))?;
    let secret = key(
        &read(secret, MAX_KEY, Some(0o077))?,
        "sail-ed25519-secret-v1",
    )
    .ok_or("invalid Kani CI signing key")?;
    let signing = SigningKey::from_bytes(&secret);
    let mut signed = MAGIC.to_vec();
    signed.extend(
        u32::try_from(document.len())
            .map_err(|error| error.to_string())?
            .to_be_bytes(),
    );
    signed.extend(document);
    let signature = signing.sign(&signed).to_bytes();
    let temporary: PathBuf = destination.with_file_name(format!(
        ".sail-kani-ci-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
    ));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| io(&error))?;
    let result = (|| {
        output.write_all(&signed)?;
        output.write_all(&signature)?;
        for (_, content) in blobs {
            output.write_all(&content)?;
        }
        std::fs::hard_link(&temporary, destination)
    })();
    let _ = std::fs::remove_file(temporary);
    result.map_err(|error| io(&error))?;
    Ok(signer(&signing.verifying_key()))
}

#[cfg(test)]
mod tests {
    use super::super::closure::{Entry, Probe, observe};
    use super::super::tests::{directory, receipt};
    use super::super::{LookupError, Prepared, Status, refused_replay};
    use super::*;
    use crate::supervise::{RECORD_KIND, Record};
    use std::fmt::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    use std::time::SystemTime;

    type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn signed_round_trip_refuses_changed_request_closure_and_captures() -> Test {
        let root = directory()?;
        let source = root.join("lib.rs");
        std::fs::write(&source, b"original")?;
        let path = source.to_str().ok_or("source path must be UTF-8")?;
        let key = sha256(b"request");
        let captured = vec![
            ("stdout".into(), b"unaltered output".to_vec()),
            cbmc_record(1, &[])?,
            cbmc_record(2, &["--sat-solver", "cadical"])?,
        ];
        let receipt = receipt(
            &key,
            vec![Entry {
                probe: Probe::File,
                path: path.into(),
                digest: observe(Probe::File, &source),
            }],
            0,
            &captured,
        )?;
        let writer = directory()?;
        let store = Store::open(&writer)?;
        store.publish(&receipt, &captured)?;
        let secret = test_key(&writer)?;
        let bundle = root.join("receipt.bin");
        let public = SigningKey::from_bytes(&[1; 32]).verifying_key();
        let expected = signer(&public);
        assert_eq!(
            store.sign_ci(&key, &receipt.closure_sha256, "repo/slot", &secret, &bundle)?,
            expected,
        );
        assert!(
            store
                .sign_ci(&key, &receipt.closure_sha256, "repo/slot", &secret, &bundle)
                .is_err(),
            "packing must not clobber an existing file"
        );

        let public_key = root.join("trusted.pub");
        let mut hex = String::new();
        for byte in public.as_bytes() {
            write!(hex, "{byte:02x}")?;
        }
        std::fs::write(&public_key, format!("sail-ed25519-public-v1 {hex}\n"))?;
        let candidate = Configuration {
            bundle: Some(bundle.clone().into()),
            public_key: Some(public_key.into()),
            scope: Some("repo/slot".into()),
        };
        let target = root.join("target");
        std::fs::DirBuilder::new().mode(0o700).create(&target)?;
        let mut reader = Store::open(&root)?;
        assert!(reader.candidates(&key).is_empty());
        reader.ci = Some(candidate);
        let prepared = Prepared {
            store: &reader,
            key: key.clone(),
            started: SystemTime::now(),
            stage: root.join("stage"),
            tool_path: "/usr/bin".into(),
            target,
            workspace_root: root.clone(),
            manifests: Vec::new(),
            members: Vec::new(),
        };
        let hit = match prepared.lookup() {
            Ok(Some(hit)) => hit,
            Ok(None) => return Err("signed bundle did not replay in the empty reader".into()),
            Err(LookupError::Capture(reason) | LookupError::Target(reason)) => {
                return Err(reason.into());
            }
        };
        assert_eq!(hit.status().signer(), Some(expected.as_str()));
        assert_eq!(hit.blobs, captured);
        assert!(reader.candidates(&key).is_empty());
        std::fs::write(&source, b"changed source")?;
        assert!(matches!(
            prepared.lookup(),
            Err(LookupError::Capture(reason)) if reason.starts_with("SAIL6372:")
        ));

        reject_modified_frames(&std::fs::read(bundle)?, &public, &key)?;
        let status = Status::Stored {
            key,
            receipt: receipt.closure_sha256,
            closure_paths: 1,
            replay_refused: None,
        };
        let value = serde_json::to_value(refused_replay(status, "SAIL6371: damaged".into()))?;
        assert_eq!(value["replay_refused"], "SAIL6371: damaged");
        Ok(())
    }

    fn test_key(directory: &Path) -> Test<PathBuf> {
        // A deterministic test key in the ordinary Sail keygen format.
        let secret = directory.join("secret");
        std::fs::write(
            &secret,
            format!("sail-ed25519-secret-v1 {}\n", "01".repeat(32)),
        )?;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600))?;
        Ok(secret)
    }

    fn cbmc_record(pid: u32, selector: &[&str]) -> Result<(String, Vec<u8>), serde_json::Error> {
        let argv: Vec<String> = ["/fixture/proof.out", "--json-ui"]
            .into_iter()
            .chain(selector.iter().copied())
            .map(str::to_owned)
            .collect();
        let mut encoded = Vec::new();
        for arg in &argv {
            encoded.extend(arg.as_bytes());
            encoded.push(0);
        }
        let record = Record {
            kind: RECORD_KIND.into(),
            version: 1,
            tool: "cbmc".into(),
            pid,
            argv,
            argv_sha256: sha256(&encoded),
            goto_file: "/fixture/proof.out".into(),
            supervised: true,
            finished: true,
            ..Record::default()
        };
        Ok((
            format!("supervision/records/cbmc-{pid}.json"),
            serde_json::to_vec(&record)?,
        ))
    }

    // The test signs a fixture independently of pack to exercise the reader
    // after signature and payload verification on a rejected producer.
    fn fixture_frame(
        receipt: Receipt,
        scope: &str,
        captures: &Blobs,
        secret: &SigningKey,
    ) -> Test<Vec<u8>> {
        let header = Header {
            scope: scope.into(),
            receipt,
        };
        let document = serde_json::to_vec(&header)?;
        let mut bytes = MAGIC.to_vec();
        bytes.extend(u32::try_from(document.len())?.to_be_bytes());
        bytes.extend(document);
        bytes.extend(secret.sign(&bytes).to_bytes());
        for (_, capture) in captures {
            bytes.extend(capture);
        }
        Ok(bytes)
    }

    #[test]
    fn pack_and_reader_both_refuse_an_unsupported_effective_cbmc_route() -> Test {
        let root = directory()?;
        let store = Store::open(&root)?;
        let key = sha256(b"request");
        let captures = vec![
            cbmc_record(1, &[])?,
            cbmc_record(2, &["--external-sat-solver", "/other/kissat"])?,
        ];
        let stored = receipt(&key, vec![], 0, &captures)?;
        store.publish(&stored, &captures)?;
        let output = root.join("receipt.bin");
        assert!(matches!(
            store.sign_ci(&key, &stored.closure_sha256, "repo/slot", &test_key(&root)?, &output),
            Err(reason) if reason.contains("Kani CI solver route")
        ));
        assert!(!output.exists());

        let secret = SigningKey::from_bytes(&[1; 32]);
        let frame = fixture_frame(stored, "repo/slot", &captures, &secret)?;
        assert!(matches!(
            unpack(&frame, &secret.verifying_key(), "repo/slot", &key),
            Err(reason) if reason.starts_with("SAIL6371: Kani CI solver route")
        ));
        Ok(())
    }

    #[test]
    fn signed_kissat_still_requires_the_readers_authenticated_stage() -> Test {
        let root = directory()?;
        let store = Store::open(&root)?;
        let key = sha256(b"request");
        let captures = vec![cbmc_record(1, &["--external-sat-solver", "kissat"])?];
        let stored = receipt(&key, vec![], 0, &captures)?;
        let secret = SigningKey::from_bytes(&[1; 32]);
        let frame = fixture_frame(stored, "repo/slot", &captures, &secret)?;
        // The trusted signature and the literal pinned route are admissible
        // before the reader resolves the executable in its own tool layout.
        let candidate = unpack(&frame, &secret.verifying_key(), "repo/slot", &key)?;
        let stage = root.join("stage");
        let prepared = Prepared {
            store: &store,
            key,
            started: SystemTime::now(),
            target: root.join("target"),
            workspace_root: root.clone(),
            manifests: Vec::new(),
            members: Vec::new(),
            tool_path: stage.join("bin").to_string_lossy().into_owned(),
            stage,
        };
        assert!(matches!(
            prepared.hit(candidate.receipt, candidate.blobs, Some(candidate.signer)),
            Err(LookupError::Capture(reason))
                if reason.starts_with("SAIL6371: Kani CI solver route")
                    && reason.to_ascii_lowercase().contains("kissat")
        ));
        Ok(())
    }

    #[test]
    fn old_signed_receipts_cannot_authorize_a_hit() -> Test {
        let key = sha256(b"request");
        let secret = SigningKey::from_bytes(&[1; 32]);
        let captures = vec![cbmc_record(1, &[])?];
        let mut old = receipt(&key, vec![], 0, &captures)?;
        old.version = 1;
        let frame = fixture_frame(old, "repo/slot", &captures, &secret)?;
        assert!(matches!(
            unpack(&frame, &secret.verifying_key(), "repo/slot", &key),
            Err(reason) if reason == "SAIL6371: invalid signed receipt header"
        ));
        Ok(())
    }

    fn reject_modified_frames(frame: &[u8], public: &VerifyingKey, key: &str) -> Test {
        let prefix = MAGIC.len() + 4;
        let size = u32::from_be_bytes(frame[MAGIC.len()..prefix].try_into()?) as usize;
        for offset in [prefix, prefix + size, frame.len() - 1] {
            let mut data = frame.to_vec();
            data[offset] ^= 1;
            assert!(matches!(
                unpack(&data, public, "repo/slot", key),
                Err(reason) if reason.starts_with("SAIL6371:")
            ));
        }
        for cut in [0, prefix, prefix + size, frame.len() - 1] {
            assert!(unpack(&frame[..cut], public, "repo/slot", key).is_err());
        }
        let mut extra = frame.to_vec();
        extra.push(0);
        assert!(unpack(&extra, public, "repo/slot", key).is_err());
        let foreign = SigningKey::from_bytes(&[2; 32]).verifying_key();
        assert!(unpack(frame, &foreign, "repo/slot", key).is_err());
        for (scope, request) in [("foreign/slot", key), ("repo/slot", "wrong")] {
            assert!(matches!(
                unpack(frame, public, scope, request),
                Err(reason) if reason.starts_with("SAIL6372:")
            ));
        }
        Ok(())
    }

    #[test]
    fn even_a_signed_capture_cannot_install_unsafe_paths() -> Test {
        let key = sha256(b"request");
        let secret = SigningKey::from_bytes(&[1; 32]);
        let captures = vec![("../escape".into(), vec![1])];
        let stored = receipt(&key, vec![], 0, &captures)?;
        let bytes = fixture_frame(stored, "test scope", &captures, &secret)?;
        assert!(matches!(
            unpack(&bytes, &secret.verifying_key(), "test scope", &key),
            Err(reason) if reason == "SAIL6371: invalid signed receipt header"
        ));
        Ok(())
    }
}
