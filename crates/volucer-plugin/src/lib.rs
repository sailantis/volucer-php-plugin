//! A language runtime's manifest: what a plugin package says about itself.
//!
//! A manifest is the whole contract between an installed runtime and Volucer. It answers, before
//! any code runs, questions that cannot be answered safely afterwards:
//!
//! - which Volucer protocol the runtime implements;
//! - which language and version it embeds;
//! - which PHP/Zend module APIs its extensions were built against;
//! - which platform and architecture it was built for;
//! - which execution modes it supports;
//! - which entry point and runtime layout belong to it.
//!
//! **The PHP version alone is not enough.** Two PHP 8.5 builds with different module API numbers
//! cannot share extensions, and a plugin that checked only `"8.5"` would load and then fail inside
//! an extension. That is why [`Manifest::validate`] requires the API numbers for a language that
//! declares them.

pub mod discovery;

use std::path::{Path, PathBuf};

use serde::Deserialize;

pub use discovery::{discover, find, matches_version, DiscoveryError, Package};

/// A runtime package's self-description.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Manifest {
    /// The plugin ABI this package implements, as `"MAJOR.MINOR"`.
    pub abi: String,
    /// What kind of plugin this is. `language` is the only kind today.
    pub kind: String,
    /// The language, e.g. `php`.
    pub language: String,
    /// The plugin's name, e.g. `volucer-php`.
    pub plugin: String,
    /// The exact language version, e.g. `8.5.12`.
    pub runtime: String,
    /// The target triple the package was built for, e.g. `x86_64-unknown-linux-gnu`.
    pub target: String,
    /// The runtime executable, relative to the package directory.
    pub host: String,

    /// The PHP module API number, for a `php` package.
    #[serde(default)]
    pub php_api: Option<u32>,
    /// The Zend module API number, for a `php` package.
    #[serde(default)]
    pub zend_module_api: Option<u32>,
    /// The php.ini the runtime loads, relative to the package directory.
    #[serde(default)]
    pub ini: Option<String>,
    /// The extension directory, relative to the package directory.
    #[serde(default)]
    pub extension_dir: Option<String>,
    /// Execution modes the runtime supports.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Why a manifest cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("cannot read {path}: {source}")]
    Read {
        /// The manifest path.
        path: String,
        /// The I/O failure.
        source: std::io::Error,
    },

    #[error("cannot parse {path}: {source}")]
    Parse {
        /// The manifest path.
        path: String,
        /// The TOML failure.
        source: toml::de::Error,
    },

    #[error("the manifest's abi {abi:?} is not MAJOR.MINOR")]
    BadAbi {
        /// The offending value.
        abi: String,
    },

    #[error("this Volucer build speaks plugin ABI {expected}, and the package speaks {found}")]
    AbiMajorMismatch {
        /// What this build supports.
        found: u32,
        /// What the package declares.
        expected: u32,
    },

    #[error("unsupported plugin kind {0:?}: the only kind today is \"language\"")]
    BadKind(String),

    #[error("a {language} package must declare {field}")]
    MissingField {
        /// The language that requires it.
        language: String,
        /// The missing field.
        field: &'static str,
    },

    #[error("{field} {value:?} must be a plain relative path inside the package")]
    BadPath {
        /// The field name.
        field: &'static str,
        /// The offending value.
        value: String,
    },

    #[error("the package names {host:?}, which does not exist")]
    MissingHost {
        /// The resolved host path.
        host: String,
    },
}

/// The plugin ABI this crate speaks, as `MAJOR.MINOR`.
///
/// A **major** mismatch is refused: the message set and the header layout are agreed by major, so
/// loading across one is a framing bug rather than a compatibility question. A newer *minor* is
/// fine, because additions are additive by construction.
pub const SUPPORTED_ABI: (u32, u32) = (1, 0);

impl Manifest {
    /// Read and validate a manifest file.
    ///
    /// # Errors
    ///
    /// [`ManifestError`] for an unreadable, unparseable or invalid manifest.
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let text = std::fs::read_to_string(path).map_err(|source| ManifestError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let manifest: Manifest = toml::from_str(&text).map_err(|source| ManifestError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// The ABI as `(major, minor)`.
    ///
    /// # Errors
    ///
    /// [`ManifestError::BadAbi`] when the value is not `MAJOR.MINOR` with two integers.
    pub fn abi_parts(&self) -> Result<(u32, u32), ManifestError> {
        let (major, minor) = self
            .abi
            .split_once('.')
            .ok_or_else(|| ManifestError::BadAbi {
                abi: self.abi.clone(),
            })?;
        let major = major.parse::<u32>().map_err(|_| ManifestError::BadAbi {
            abi: self.abi.clone(),
        })?;
        let minor = minor.parse::<u32>().map_err(|_| ManifestError::BadAbi {
            abi: self.abi.clone(),
        })?;
        Ok((major, minor))
    }

    /// Check everything that can be checked without executing the package.
    ///
    /// # Errors
    ///
    /// [`ManifestError`] naming the first problem found.
    pub fn validate(&self) -> Result<(), ManifestError> {
        let (major, _minor) = self.abi_parts()?;
        if major != SUPPORTED_ABI.0 {
            return Err(ManifestError::AbiMajorMismatch {
                found: major,
                expected: SUPPORTED_ABI.0,
            });
        }
        if self.kind != "language" {
            return Err(ManifestError::BadKind(self.kind.clone()));
        }
        if self.language == "php" {
            if self.php_api.is_none() {
                return Err(ManifestError::MissingField {
                    language: self.language.clone(),
                    field: "php_api",
                });
            }
            if self.zend_module_api.is_none() {
                return Err(ManifestError::MissingField {
                    language: self.language.clone(),
                    field: "zend_module_api",
                });
            }
        }
        check_relative("host", &self.host)?;
        if let Some(ini) = &self.ini {
            check_relative("ini", ini)?;
        }
        if let Some(dir) = &self.extension_dir {
            check_relative("extension_dir", dir)?;
        }
        Ok(())
    }

    /// The runtime executable, resolved against the package directory.
    ///
    /// # Errors
    ///
    /// [`ManifestError::MissingHost`] when the resolved path does not exist. A manifest that names
    /// a file nobody installed is a packaging bug, and finding it at startup is the only cheap
    /// moment to find it.
    pub fn host_path(&self, package_dir: &Path) -> Result<PathBuf, ManifestError> {
        let path = package_dir.join(&self.host);
        if path.is_file() {
            Ok(path)
        } else {
            Err(ManifestError::MissingHost {
                host: path.display().to_string(),
            })
        }
    }
}

/// Reject an absolute path, a parent traversal, or an empty component.
///
/// A manifest is untrusted input: a package that named `../../etc/passwd` as its host would make
/// Volucer execute a file of the installer's choosing. This is a string check rather than a
/// `canonicalize` because the file need not exist yet when the shape is validated.
fn check_relative(field: &'static str, value: &str) -> Result<(), ManifestError> {
    let bad = value.is_empty()
        || value.starts_with('/')
        || value.starts_with('\\')
        || value.contains("..")
        || Path::new(value).is_absolute()
        || value.split(['/', '\\']).any(str::is_empty);
    if bad {
        Err(ManifestError::BadPath {
            field,
            value: value.to_owned(),
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_text(extra: &str) -> String {
        format!(
            r#"
abi = "1.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "8.5.12"
target = "x86_64-unknown-linux-gnu"
host = "volucer-php-host"
{extra}
"#
        )
    }

    fn php_manifest_text() -> String {
        manifest_text(
            r#"php_api = 20250925
zend_module_api = 20250925
capabilities = ["worker", "per_request"]
"#,
        )
    }

    #[test]
    fn a_complete_php_manifest_is_accepted() {
        let manifest: Manifest = toml::from_str(&php_manifest_text()).unwrap();
        assert!(manifest.validate().is_ok());
        assert_eq!(manifest.abi_parts().unwrap(), (1, 0));
        assert_eq!(manifest.runtime, "8.5.12");
        assert_eq!(manifest.capabilities, vec!["worker", "per_request"]);
    }

    #[test]
    fn a_major_abi_mismatch_is_refused() {
        let text = php_manifest_text().replace(r#"abi = "1.0""#, r#"abi = "2.0""#);
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::AbiMajorMismatch { found: 2, .. })
        ));
    }

    #[test]
    fn a_newer_minor_is_accepted_because_additions_are_additive() {
        let text = php_manifest_text().replace(r#"abi = "1.0""#, r#"abi = "1.7""#);
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn a_malformed_abi_is_refused() {
        for bad in ["1", "1.0.0", "x.0", "1.y"] {
            let text = php_manifest_text().replace(r#"abi = "1.0""#, &format!(r#"abi = "{bad}""#));
            let manifest: Manifest = toml::from_str(&text).unwrap();
            assert!(
                matches!(manifest.validate(), Err(ManifestError::BadAbi { .. })),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn a_php_package_must_declare_its_module_apis() {
        let manifest: Manifest = toml::from_str(&manifest_text("")).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::MissingField {
                field: "php_api",
                ..
            })
        ));
    }

    #[test]
    fn a_package_cannot_escape_its_own_directory() {
        for bad in ["../host", "/usr/bin/host", "sub/../../host", ""] {
            let text = php_manifest_text().replace(
                r#"host = "volucer-php-host""#,
                &format!(r#"host = "{bad}""#),
            );
            let manifest: Manifest = toml::from_str(&text).unwrap();
            assert!(
                matches!(
                    manifest.validate(),
                    Err(ManifestError::BadPath { field: "host", .. })
                ),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn an_unknown_kind_is_refused_by_name() {
        let text = php_manifest_text().replace(r#"kind = "language""#, r#"kind = "framework""#);
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::BadKind(_))
        ));
    }

    #[test]
    fn a_missing_host_file_is_reported_at_startup() {
        let dir = std::env::temp_dir().join("volucer-plugin-manifest-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest: Manifest = toml::from_str(&php_manifest_text()).unwrap();
        assert!(matches!(
            manifest.host_path(&dir),
            Err(ManifestError::MissingHost { .. })
        ));
        std::fs::write(dir.join("volucer-php-host"), b"").unwrap();
        assert!(manifest.host_path(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
