//! The hosts Sail's Kani runtime is pinned for (ADR 0196).
//!
//! Each supported host has its own fork release, its own bundle pin and its
//! own Rust payload inventory. Names that depend on the host (the runtime
//! directory, the stage and its manifest) carry its suffix, so two hosts
//! never share a runtime, stage or store identity.

/// The pinned payloads of one host's runtime.
#[derive(Clone, Copy, Debug)]
pub struct Pins {
    /// The fork bundle pin: `engine/kani/fork-bundle-<os>.json`.
    pub fork_bundle: &'static str,
    /// The Rust toolchain pin: `engine/kani/toolchain-<os>.json`.
    pub toolchain: &'static str,
    /// Number of files in the authenticated Rust payload.
    pub rust_files: usize,
    /// Total bytes of the authenticated Rust payload.
    pub rust_bytes: u64,
    /// SHA-256 of the Rust payload's canonical inventory.
    pub rust_tree: &'static str,
}

/// One host Sail can run Kani on.
#[derive(Clone, Copy, Debug)]
pub struct Host {
    /// Rust target triple, as in Kani's and rustup's archive names.
    pub triple: &'static str,
    /// Suffix of host-specific directory names, such as `linux-x86_64`.
    pub suffix: &'static str,
    /// The pin files' name part: `engine/kani/{fork-bundle,bundle,toolchain}-<pins>.json`.
    pub pin_name: &'static str,
    /// Release of Sail's Kani fork whose bundle is this host's runtime.
    pub runtime_release: &'static str,
    /// The pinned payloads, once this host's bundle is published and pinned.
    pub pins: Option<Pins>,
}

/// Native Linux x86-64.
pub const LINUX_X86_64: Host = Host {
    triple: "x86_64-unknown-linux-gnu",
    suffix: "linux-x86_64",
    pin_name: "linux",
    runtime_release: "sail-kani-0.68.0-2",
    pins: Some(Pins {
        fork_bundle: include_str!("../resources/engine/kani/fork-bundle-linux.json"),
        toolchain: include_str!("../resources/engine/kani/toolchain-linux.json"),
        rust_files: 7_017,
        rust_bytes: 1_586_050_167,
        rust_tree: "f2fdf9b82a0521dd8c88fc10cef8e217cf42d855252786492564d82fa7cc4dbe",
    }),
};

/// macOS on Apple silicon.
pub const MACOS_AARCH64: Host = Host {
    triple: "aarch64-apple-darwin",
    suffix: "macos-aarch64",
    pin_name: "macos",
    runtime_release: "sail-kani-0.68.0-4",
    pins: Some(Pins {
        fork_bundle: include_str!("../resources/engine/kani/fork-bundle-macos.json"),
        toolchain: include_str!("../resources/engine/kani/toolchain-macos.json"),
        rust_files: 7_018,
        rust_bytes: 1_185_700_999,
        rust_tree: "7146b3b565ff84567af68ce129e9219cd961cd1ba15981b047250caae0997cb4",
    }),
};

/// The host this build runs on, when Sail supports Kani there.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const CURRENT: Option<Host> = Some(LINUX_X86_64);
/// The host this build runs on, when Sail supports Kani there.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const CURRENT: Option<Host> = Some(MACOS_AARCH64);
/// The host this build runs on, when Sail supports Kani there.
#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
)))]
pub const CURRENT: Option<Host> = None;

/// The current host's suffix for host-specific names.
pub const SUFFIX: &str = match CURRENT {
    Some(host) => host.suffix,
    None => "unsupported",
};

/// The current host's pin file name part (`linux` where Kani is unsupported,
/// where nothing is authenticated).
pub const PIN_NAME: &str = match CURRENT {
    Some(host) => host.pin_name,
    None => "linux",
};

/// The repository path of the current host's stock Kani pin, the
/// conformance oracle.
#[must_use]
pub fn stock_pin() -> String {
    format!("engine/kani/bundle-{PIN_NAME}.json")
}

/// The current host's pins, when it has them.
#[must_use]
pub const fn pins() -> Option<Pins> {
    match CURRENT {
        Some(host) => host.pins,
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_host_names_its_own_release_and_triple() -> Result<(), Box<dyn std::error::Error>> {
        for host in [LINUX_X86_64, MACOS_AARCH64] {
            let pins = host.pins.ok_or("every supported host is pinned")?;
            let pin: serde_json::Value = serde_json::from_str(pins.fork_bundle)?;
            assert_eq!(pin["release_tag"], host.runtime_release);
            assert_eq!(pin["host"], host.triple);
            assert_eq!(pin["fork_repo"], "Chelis-Lang/kani");
            let toolchain: serde_json::Value = serde_json::from_str(pins.toolchain)?;
            assert_eq!(toolchain["host"], host.triple);
            assert_eq!(toolchain["toolchain"], pin["rust_toolchain"]);
        }
        assert_ne!(LINUX_X86_64.suffix, MACOS_AARCH64.suffix);
        assert_ne!(LINUX_X86_64.runtime_release, MACOS_AARCH64.runtime_release);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn linux_names_are_unchanged() {
        assert_eq!(SUFFIX, "linux-x86_64");
        assert_eq!(crate::tools::RUNTIME_RELEASE, "sail-kani-0.68.0-2");
    }
}
