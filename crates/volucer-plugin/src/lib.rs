//! A language runtime's manifest: re-exported from `volucer-module`, where the host owns it.
//!
//! # Why this crate still exists, and what it no longer defines
//!
//! It used to define [`Manifest`] itself. That was wrong for the same reason the *loader* moved into
//! the Volucer repository: a manifest is a promise the **host** enforces, so a type that lives in the
//! plugin's own repository can be changed to match whatever the plugin happens to do. The version
//! numbers in it are compared against the module's own report, and the host is the side that refuses
//! the mismatch.
//!
//! What remains here is convenience for the plugin's own build and packaging steps: one dependency to
//! name, and the PHP-specific helpers a package author wants. The types themselves have one definition
//! and one owner.
//!
//! # What a manifest answers
//!
//! - which module ABI the package implements;
//! - which language and exact version it embeds;
//! - which PHP/Zend module APIs its extensions were built against;
//! - which platform and architecture it was built for;
//! - which execution modes it supports;
//! - which artifacts belong to it — a module, an isolated host, or both.
//!
//! **The PHP version alone is not enough.** Two PHP 8.5 builds with different module API numbers
//! cannot share extensions, and a check that compared only `"8.5"` would pass and then fail inside an
//! extension. [`Manifest::validate`] therefore requires the API numbers for a language that declares
//! them.

pub use volucer_module::discovery::{
    discover, find, matches_version, DiscoveryError, Package, MANIFEST_NAME, SEARCH_PATH_ENV,
};
pub use volucer_module::{Capability, Manifest, ManifestError, SUPPORTED_ABI};

pub mod install;

pub use install::{install, verify_sums, write_sums, InstallError, Installed, SUMS_NAME};

/// Whether a package provides a loadable module, and where its manifest says it is.
///
/// A one-call answer to the question a packaging script actually asks, which would otherwise be
/// [`Manifest::claims`] plus a match on the capability plus a path resolution.
///
/// # Errors
///
/// [`ManifestError::MissingFile`] when the package claims `embedded` but the module is not there.
pub fn embedded_module(
    manifest: &Manifest,
    package_dir: &std::path::Path,
) -> Result<std::path::PathBuf, ManifestError> {
    manifest.module_path(package_dir)
}
