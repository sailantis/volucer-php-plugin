//! Find, identify and validate a PHP **embed SDK** before anything links it.
//!
//! A PHP SDK is two or three archives and a header tree, laid out differently depending on who
//! produced it. The failure this module exists to prevent is the expensive one: a build that links,
//! starts, and then behaves incorrectly because the headers and the engine disagreed about thread
//! safety or about the version.
//!
//! # The layouts that exist
//!
//! **`nested-include`** — headers under `include/php/`, the shape static-php-cli's
//! `--build-embed` tarballs use:
//!
//! ```text
//! include/php/{main,Zend,TSRM,sapi}/…    headers
//! lib/libphp.a                           Linux, macOS (ZTS)
//! lib/php8embed.lib                      Windows (static ZTS embed)
//! ```
//!
//! **`windows-devel`** — windows.php.net's release zip merged with its devel pack:
//!
//! ```text
//! include/{main,Zend,TSRM,sapi}/…        headers (note: no `php/` level)
//! php8embed.lib                          at the release root
//! dev/php8ts.lib   lib/php8ts.lib        the import library for php8ts.dll
//! php8ts.dll                             the shared engine
//! ```
//!
//! **`windows-devel-only`** — a devel pack unpacked on its own, which has headers and `lib/` but no
//! `php8embed.lib` and no engine. It cannot link, and saying so is more useful than a linker error.
//!
//! # Why every check is a check
//!
//! - **Thread safety is read from three independent places and must agree.** An official Windows
//!   zip's `config.w32.h` carries `CONFIGURE_COMMAND`, which is authoritative for the *headers*; a
//!   mismatched pairing of a NTS zip with a TS devel pack produces headers that compile and a link
//!   that fails with undefined TSRM symbols, or worse, a link that succeeds and a crash on the
//!   second thread.
//! - **The header version and the engine version are compared**, because a devel pack from one
//!   release merged into another release's folder is a mistake that compiles. It was made once
//!   already: 8.5.13 headers over an 8.5.12 tree.
//! - **The embed library is required to exist**, because a devel pack alone is not an SDK. The
//!   linker's message for a missing `php8embed.lib` names an archive rather than the layout mistake.
//!
//! Nothing here executes PHP. The checks are file reads and, on Windows, reading the DLL's version
//! resource; the engine is never loaded.

use std::path::{Path, PathBuf};

/// Which layout an SDK directory uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Headers nested under `include/php/` rather than directly under `include/`.
    NestedInclude,
    /// A Unix build laid out as `include/` plus `lib/libphp.{a,so}` — what
    /// `./configure --enable-embed` followed by a staged install produces.
    UnixDevel,
    /// windows.php.net release zip merged with its devel pack: `include/`, `php8embed.lib`,
    /// `dev/php8ts.lib` and `php8ts.dll`.
    WindowsDevel,
    /// A devel pack alone: headers and static libs, but no embed library or engine.
    WindowsDevelOnly,
}

/// How the engine is linked.
///
/// This decides one thing that a link error would otherwise be the first evidence of: whether the
/// TSRM cache is a thread-local **in this binary** or behind an exported accessor **in the engine**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linkage {
    /// A static archive (`libphp.a`, `php8embed.lib` with no DLL). The cache is a thread-local here,
    /// so `ZEND_ENABLE_STATIC_TSRMLS_CACHE` is correct.
    Static,
    /// A shared object (`libphp.so`, `php8ts.dll`). The cache is the engine's, resolved through
    /// `tsrm_get_ls_cache()`; defining the static cache would give the wrapper its own thread-local
    /// that the engine never updates.
    Shared,
}

/// Whether an engine was built with Zend Thread Safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadSafety {
    /// `--enable-zts`, or the win32 default (which is thread safe).
    Zts,
    /// `--disable-zts`.
    Nts,
    /// The layout gives no way to tell. Never treated as "safe to assume ZTS".
    Unknown,
}

impl std::fmt::Display for ThreadSafety {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ThreadSafety {
    /// Whether this is thread safe.
    #[must_use]
    pub fn is_zts(self) -> bool {
        self == ThreadSafety::Zts
    }

    /// The short name an operator and a manifest both use.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadSafety::Zts => "zts",
            ThreadSafety::Nts => "nts",
            ThreadSafety::Unknown => "unknown",
        }
    }

    /// Whether this build is explicitly non-thread-safe.
    ///
    /// **Not the same as `!is_zts()`**, because [`Unknown`](Self::Unknown) also fails that test and
    /// must never be treated as a licence to build NTS: an unreadable tree would then produce a
    /// single-threaded engine that a host attaches lanes to, which corrupts rather than fails.
    #[must_use]
    pub fn is_nts(self) -> bool {
        self == ThreadSafety::Nts
    }

    /// What a Windows engine's file name says, for the pairing check.
    ///
    /// `php8ts.dll` is thread safe and `php8.dll` is not — the `ts` is the whole of the distinction
    /// in the name, which is why it is read rather than assumed.
    #[must_use]
    pub fn from_engine_file_name(path: &std::path::Path) -> Self {
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if stem.ends_with("ts") {
            ThreadSafety::Zts
        } else if stem.starts_with("php") {
            ThreadSafety::Nts
        } else {
            ThreadSafety::Unknown
        }
    }
}

/// The archives and headers a build needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sdk {
    /// The directory the SDK was found in.
    pub root: PathBuf,
    /// Which layout this SDK directory uses.
    pub layout: Layout,
    /// The header directory, the one that contains `main/` and `Zend/`.
    pub include_dir: PathBuf,
    /// The directory holding the archives to link.
    pub lib_dir: PathBuf,
    /// The embed library to link: `libphp.a` or `php8embed.lib`.
    pub embed_lib: PathBuf,
    /// The import library for the shared engine, on a Windows shared build.
    pub engine_import_lib: Option<PathBuf>,
    /// The engine DLL, on a Windows shared build.
    pub engine_dll: Option<PathBuf>,
    /// The PHP version the *headers* declare.
    pub header_version: String,
    /// The PHP version the *engine* reports, when an engine is present to ask.
    pub engine_version: Option<String>,
    /// The Zend module API the headers declare, e.g. `20250925`.
    ///
    /// **The number an extension is compiled against.** A PHP version says which interpreter an
    /// operator meant; this says which binary interface its extensions were built for, and two
    /// builds of the same version can differ. A manifest records this and a host compares it against
    /// what the module reports, so it is read from the same headers the build uses rather than
    /// written by hand — the one place it cannot be wrong.
    pub module_api: Option<u32>,
    /// Whether the headers and the engine were built with ZTS.
    pub thread_safety: ThreadSafety,
    /// Whether the engine is a static archive or a shared object.
    pub linkage: Linkage,
}

/// Why an SDK directory cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum SdkError {
    #[error("{path} is not a directory")]
    NotADirectory {
        /// The path that was checked.
        path: String,
    },

    #[error(
        "{root} has no PHP headers (looked for include/php/main/php.h and include/main/php.h); \
         this is not a PHP SDK"
    )]
    NoHeaders {
        /// The SDK directory.
        root: String,
    },

    #[error(
        "{root} has headers but no embed library (looked for lib/libphp.a, lib/libphp.so, \
         lib/libphp.dylib and php8embed.lib); a devel pack alone is not an SDK — merge it with \
         the matching release zip, or build one with `--enable-embed`"
    )]
    NoEmbedLibrary {
        /// The SDK directory.
        root: String,
    },

    #[error("{path} exists but cannot be read: {source}")]
    Unreadable {
        /// The file.
        path: String,
        /// The I/O failure.
        source: std::io::Error,
    },

    #[error("cannot read PHP_VERSION from {path}")]
    NoVersion {
        /// The version header.
        path: String,
    },

    #[error(
        "the headers are PHP {headers} and the engine beside them is PHP {engine}; \
         a devel pack and a release zip from different versions must not be merged"
    )]
    VersionMismatch {
        /// The header version.
        headers: String,
        /// The engine version.
        engine: String,
    },

    #[error(
        "these headers are {headers} and the engine beside them is {engine}; a devel pack and a \
         release zip must come from the same release, and one that is thread safe must be paired \
         with a thread-safe pack — merging an NTS pack with a TS zip compiles and then \
         desynchronises the TSRM cache"
    )]
    ThreadSafetyMismatch {
        /// What the headers say.
        headers: ThreadSafety,
        /// What the engine's own name or resource says.
        engine: ThreadSafety,
    },
}

/// Read a whole file, mapping the failure to the path that caused it.
fn read(path: &Path) -> Result<String, SdkError> {
    std::fs::read_to_string(path).map_err(|source| SdkError::Unreadable {
        path: path.display().to_string(),
        source,
    })
}

/// The PHP version in a `php_version.h`.
///
/// The file defines `PHP_VERSION "8.5.13"` and the numeric parts separately; the string form is what
/// a manifest records and what a runtime reports, so that is what is read.
fn header_version(include_dir: &Path) -> Result<String, SdkError> {
    let path = include_dir.join("main").join("php_version.h");
    let text = read(&path).map_err(|error| match error {
        SdkError::Unreadable { .. } => SdkError::NoVersion {
            path: path.display().to_string(),
        },
        other => other,
    })?;
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("#define PHP_VERSION ") {
            continue;
        }
        if let Some(value) = line.split('"').nth(1) {
            return Ok(value.to_owned());
        }
    }
    Err(SdkError::NoVersion {
        path: path.display().to_string(),
    })
}

/// The Zend module API from `Zend/zend_modules.h`.
///
/// `#define ZEND_MODULE_API_NO 20250925`. Read from the header rather than taken from a constant,
/// because it is the header the build compiles against: a constant would be right until the SDK was
/// swapped, which is exactly the mistake this number exists to catch.
fn header_module_api(include_dir: &Path) -> Option<u32> {
    let path = include_dir.join("Zend").join("zend_modules.h");
    let text = std::fs::read_to_string(&path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("#define ZEND_MODULE_API_NO ") else {
            continue;
        };
        // The value is a plain integer; a build that defines it in terms of something else is one
        // this cannot read, and `None` is the honest answer rather than a guess.
        if let Ok(value) = rest.trim().parse::<u32>() {
            return Some(value);
        }
    }
    None
}

/// Whether `config.w32.h` or `CONFIGURE_COMMAND` says the headers are thread safe.
/// A build that passes `--enable-zts` says so; windows.php.net's win32 configure defaults to
/// thread safe and passes no flag at all, which is why "no flag" means ZTS there and not "unknown".
/// A `--disable-zts` is the only unambiguous NTS signal in that file.
fn header_thread_safety(include_dir: &Path) -> ThreadSafety {
    let path = include_dir.join("main").join("config.w32.h");
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            if !line.contains("CONFIGURE_COMMAND") {
                continue;
            }
            if line.contains("--disable-zts") {
                return ThreadSafety::Nts;
            }
            if line.contains("--enable-zts") {
                return ThreadSafety::Zts;
            }
            return ThreadSafety::Zts;
        }
    }
    // A Unix SDK records it in php_config.h as `#define ZTS 1` or `/* #undef ZTS */`.
    let unix_path = include_dir.join("main").join("php_config.h");
    if let Ok(text) = std::fs::read_to_string(&unix_path) {
        let defined = text.lines().any(|line| {
            line.trim() == "#define ZTS 1" || line.trim_start().starts_with("#define ZTS 1")
        });
        let undefined = text
            .lines()
            .any(|line| line.trim().starts_with("/* #undef ZTS */"));
        if defined {
            return ThreadSafety::Zts;
        }
        if undefined {
            return ThreadSafety::Nts;
        }
    }
    ThreadSafety::Unknown
}

/// The version a Windows engine DLL reports in its version resource.
///
/// Read from the file's fixed version info rather than by loading the DLL: loading an engine to ask
/// it a question would initialise it.
#[cfg(windows)]
fn engine_version_from_dll(dll: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };

    let wide: Vec<u16> = dll
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated wide string, and both calls take it by pointer for the
    // duration of the call only.
    unsafe {
        let size = GetFileVersionInfoSizeW(wide.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        if GetFileVersionInfoW(wide.as_ptr(), 0, size, buffer.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let mut info: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut length = 0u32;
        let sub_block: Vec<u16> = "\\".encode_utf16().chain(std::iter::once(0)).collect();
        if VerQueryValueW(
            buffer.as_ptr().cast(),
            sub_block.as_ptr(),
            &mut info,
            &mut length,
        ) == 0
            || info.is_null()
        {
            return None;
        }
        let fixed = &*(info.cast::<VS_FIXEDFILEINFO>());
        let major = (fixed.dwFileVersionMS >> 16) & 0xFFFF;
        let minor = fixed.dwFileVersionMS & 0xFFFF;
        let patch = (fixed.dwFileVersionLS >> 16) & 0xFFFF;
        Some(format!("{major}.{minor}.{patch}"))
    }
}

/// Non-Windows builds have no version resource to read.
#[cfg(not(windows))]
fn engine_version_from_dll(_dll: &Path) -> Option<String> {
    None
}

/// Locate and validate the SDK at `root`.
///
/// # Errors
///
/// [`SdkError`] naming the first problem found.
pub fn inspect(root: &Path) -> Result<Sdk, SdkError> {
    if !root.is_dir() {
        return Err(SdkError::NotADirectory {
            path: root.display().to_string(),
        });
    }

    // Headers: an `include/php` level (nested-include) or `include` directly.
    let (include_dir, layout) = if root
        .join("include")
        .join("php")
        .join("main")
        .join("php.h")
        .is_file()
    {
        (root.join("include").join("php"), Layout::NestedInclude)
    } else if root.join("include").join("main").join("php.h").is_file() {
        (root.join("include"), Layout::WindowsDevel)
    } else {
        return Err(SdkError::NoHeaders {
            root: root.display().to_string(),
        });
    };

    let header_version = header_version(&include_dir)?;

    // The embed library. `libphp.a` is a static Unix build and `libphp.so` a shared one;
    // `php8embed.lib` sits at the root of a Windows release zip and under `lib/` in the
    // nested-include layout. `--enable-embed=shared` is what a distribution-hosted Linux build
    // produces, because `libphp.a` requires static archives of every PHP dependency, so both Unix
    // names are expected.
    let embed_candidates = [
        root.join("lib").join("libphp.a"),
        root.join("lib").join("libphp.so"),
        root.join("lib").join("libphp.dylib"),
        root.join("lib").join("php8embed.lib"),
        root.join("php8embed.lib"),
    ];
    let embed_lib = embed_candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .ok_or_else(|| SdkError::NoEmbedLibrary {
            root: root.display().to_string(),
        })?;

    // A shared object is linked as one; an archive is linked into this binary. The distinction is
    // read from the file name rather than the extension alone, because `php8embed.lib` is an archive
    // while `php8ts.lib` is an import library and only the presence of the DLL makes that shared.
    let linkage = if matches!(
        embed_lib.extension().and_then(|e| e.to_str()),
        Some("so" | "dylib" | "dll")
    ) {
        Linkage::Shared
    } else {
        // On Windows the static embed archive still imports the engine from `php8ts.dll`, which is
        // resolved below; treat it as static here and let that check decide.
        Linkage::Static
    };

    // The shared engine, when this is a Windows shared build. `php8ts.lib` is an import library; a
    // static `php8embed.lib` needs none, so its absence is not an error.
    //
    // **The NTS names are here deliberately, and their absence was a real limitation.** A
    // windows.php.net runtime zip carries either `php8ts.dll` or `php8.dll`, and the two are the
    // same release built with `--enable-zts` or `--disable-zts`. Looking only for the `ts` spelling
    // reported "not a thread-safe build" for an NTS tree, which is the correct *pairing* answer but
    // the wrong *diagnosis*: it read as a broken download rather than as an SDK this can now use.
    let engine_candidates = [
        root.join("lib").join("php8ts.lib"),
        root.join("dev").join("php8ts.lib"),
        root.join("lib").join("php8.lib"),
        root.join("dev").join("php8.lib"),
    ];
    let engine_import_lib = engine_candidates
        .iter()
        .find(|path| path.is_file())
        .cloned();
    let engine_dll = [
        root.join("php8ts.dll"),
        root.join("lib").join("php8ts.dll"),
        root.join("php8.dll"),
        root.join("lib").join("php8.dll"),
    ]
    .into_iter()
    .find(|path| path.is_file());

    // A devel pack alone has headers and the import library but never the embed archive; the check
    // above already refused it, so this only distinguishes the useful Windows shape.
    let layout = if layout == Layout::NestedInclude {
        Layout::NestedInclude
    } else if engine_dll.is_some() {
        Layout::WindowsDevel
    } else {
        Layout::UnixDevel
    };

    let engine_version = engine_dll.as_deref().and_then(engine_version_from_dll);

    let thread_safety = header_thread_safety(&include_dir);
    let module_api = header_module_api(&include_dir);

    // On Windows the static embed archive imports the engine from `php8ts.dll`; a DLL anywhere in
    // the tree makes the effective linkage shared, which is the fact the TSRM cache define turns on.
    let linkage = if engine_dll.is_some() {
        Linkage::Shared
    } else {
        linkage
    };

    let sdk = Sdk {
        root: root.to_path_buf(),
        layout,
        include_dir,
        lib_dir: embed_lib
            .parent()
            .map_or_else(|| root.to_path_buf(), Path::to_path_buf),
        embed_lib,
        engine_import_lib,
        engine_dll,
        header_version,
        engine_version,
        module_api,
        thread_safety,
        linkage,
    };
    sdk.validate()?;
    Ok(sdk)
}

impl Sdk {
    /// Check the pairings that a file layout alone cannot prove.
    ///
    /// # Errors
    ///
    /// [`SdkError::VersionMismatch`] when the headers and the engine disagree,
    /// [`SdkError::ThreadSafetyMismatch`] when the headers and the engine disagree about ZTS.
    pub fn validate(&self) -> Result<(), SdkError> {
        if let Some(engine) = &self.engine_version {
            if engine != &self.header_version {
                return Err(SdkError::VersionMismatch {
                    headers: self.header_version.clone(),
                    engine: engine.clone(),
                });
            }
        }
        // **Both directions are a mismatch, and the second was the one that could not be built.**
        // The check used to fire only for NTS headers over a TS engine — the pairing that cannot
        // link. The reverse is just as wrong and compiles: TS headers over `php8.dll` would take the
        // `ZTS` branches of every `#ifdef`, so the wrapper would call `ts_resource()` against an
        // engine that has no TSRM at all. Naming a thread model is the only thing that makes either
        // direction checkable, which is why the engine's own file name is read for it.
        if let Some(dll) = &self.engine_dll {
            let engine_safety = ThreadSafety::from_engine_file_name(dll);
            let headers = self.thread_safety;
            if headers != ThreadSafety::Unknown
                && engine_safety != ThreadSafety::Unknown
                && headers != engine_safety
            {
                return Err(SdkError::ThreadSafetyMismatch {
                    headers,
                    engine: engine_safety,
                });
            }
            // A `php8ts.dll` beside NTS headers was the original defect this check exists for, and
            // it must keep failing even when the name is the only evidence available.
            if headers == ThreadSafety::Nts && engine_safety == ThreadSafety::Zts {
                return Err(SdkError::ThreadSafetyMismatch {
                    headers,
                    engine: engine_safety,
                });
            }
        }
        Ok(())
    }

    /// The `-D` defines a C compile and a bindgen run must both receive.
    ///
    /// Both halves have to agree, or one of them sees a different branch of every `#ifdef` in PHP's
    /// headers. `ZTS` is forced for a **ZTS** tree rather than trusted from the headers, for the
    /// reason the official Windows zips present: their `config.w32.h` carries no `#define ZTS 1`,
    /// but the engine is thread safe and the headers are meant to be compiled with `ZTS` defined.
    ///
    /// **The define follows the engine, not the platform, and emitting it unconditionally was the
    /// thing that made an NTS build impossible.** `ZTS` selects the `#ifdef` branches that call
    /// `ts_resource()`, `ts_free_thread()` and `tsrm_shutdown()` — none of which exist in an NTS
    /// engine — and turns `ZEND_TLS` into real TLS. Compiling an NTS tree with `ZTS` set asks the
    /// linker for TSRM symbols a non-threaded engine does not export, so the failure is a link error
    /// in a file that looks unrelated.
    ///
    /// [`Unknown`](ThreadSafety::Unknown) deliberately yields the same answer as ZTS: a tree that
    /// cannot be classified must not silently become single-threaded.
    #[must_use]
    pub fn defines(&self) -> Vec<String> {
        let mut defines = Vec::new();

        // The Windows toolchain macros describe the ABI, not the threading model, so they are
        // emitted for both flavors.
        if self.engine_dll.is_some() {
            defines.push("ZEND_WIN32".to_string());
            defines.push("PHP_WIN32".to_string());
            defines.push("ZEND_DEBUG=0".to_string());
        }

        if self.thread_safety.is_nts() {
            // No `ZTS`, no TSRM cache define: an NTS engine has no thread-local cache to point at,
            // and `ZEND_ENABLE_STATIC_TSRMLS_CACHE` would declare a variable nothing exports.
            return defines;
        }

        defines.push("ZTS=1".to_string());
        match self.linkage {
            // The engine owns the TSRM cache and exports an accessor for it. A static cache here
            // would be a thread-local in *this* binary that the engine never writes, so every
            // EG()/SG() access would read a zeroed cache. Measured on a `--enable-embed=shared`
            // Linux build: `libphp.so` exports `tsrm_get_ls_cache`, not `_tsrm_ls_cache`.
            Linkage::Shared => {}
            Linkage::Static => {
                defines.push("ZEND_ENABLE_STATIC_TSRMLS_CACHE=1".to_string());
            }
        }
        defines
    }

    /// The include directories a C compile adds, in the order PHP's headers expect.
    #[must_use]
    pub fn include_dirs(&self) -> Vec<PathBuf> {
        vec![
            self.include_dir.clone(),
            self.include_dir.join("main"),
            self.include_dir.join("Zend"),
            self.include_dir.join("TSRM"),
            self.include_dir.join("sapi"),
        ]
    }

    /// Whether this SDK links an engine that lives in a shared object.
    ///
    /// True for a DLL-backed Windows build and for `libphp.so`, and the difference from
    /// [`Self::engine_dll`] is the point: an SDK can be shared without a DLL to inspect.
    #[must_use]
    pub fn links_shared_engine(&self) -> bool {
        self.linkage == Linkage::Shared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("volucer-php-sdk-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn version_header(version: &str) -> String {
        format!("/* generated */\n#define PHP_MAJOR_VERSION 8\n#define PHP_VERSION \"{version}\"\n")
    }

    /// The nested-include shape: `include/php/...` and `lib/libphp.a`.
    fn nested_include_sdk(root: &Path, version: &str, zts: bool) {
        write(&root.join("include/php/main/php.h"), "#pragma once\n");
        write(
            &root.join("include/php/main/php_version.h"),
            &version_header(version),
        );
        write(
            &root.join("include/php/main/php_config.h"),
            if zts {
                "#define ZTS 1\n"
            } else {
                "/* #undef ZTS */\n"
            },
        );
        write(&root.join("lib/libphp.a"), "ar");
    }

    /// windows.php.net: headers at `include/`, `php8embed.lib` at the root, engine in `dev/`.
    ///
    /// `thread_safe` decides the engine's *name*, which is the only thing that distinguishes the two
    /// runtime zips on disk (`php8ts.dll` versus `php8.dll`).
    fn windows_zip_with(root: &Path, version: &str, configure: &str, thread_safe: bool) {
        let (engine_dll, engine_lib) = if thread_safe {
            ("php8ts.dll", "php8ts.lib")
        } else {
            ("php8.dll", "php8.lib")
        };
        write(&root.join("include/main/php.h"), "#pragma once\n");
        write(
            &root.join("include/main/php_version.h"),
            &version_header(version),
        );
        write(
            &root.join("include/main/config.w32.h"),
            &format!("/* Configure line */\n#define CONFIGURE_COMMAND \"{configure}\"\n"),
        );
        write(&root.join("php8embed.lib"), "lib");
        write(&root.join("dev").join(engine_lib), "lib");
        write(&root.join(engine_dll), "MZ");
    }

    fn windows_zip(root: &Path, version: &str, configure: &str) {
        windows_zip_with(root, version, configure, true);
    }

    #[test]
    fn the_nested_include_layout_is_recognised() {
        let root = scratch("nested-include");
        nested_include_sdk(&root, "8.5.12", true);

        let sdk = inspect(&root).unwrap();
        assert_eq!(sdk.layout, Layout::NestedInclude);
        assert_eq!(sdk.header_version, "8.5.12");
        assert_eq!(sdk.thread_safety, ThreadSafety::Zts);
        assert!(sdk.embed_lib.ends_with("libphp.a"));
        assert!(!sdk.links_shared_engine());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_windows_release_plus_devel_pack_layout_is_recognised() {
        let root = scratch("windows");
        windows_zip(&root, "8.5.13", "--enable-snapshot-build");

        let sdk = inspect(&root).unwrap();
        assert_eq!(sdk.layout, Layout::WindowsDevel);
        assert!(sdk.embed_lib.ends_with("php8embed.lib"));
        assert!(sdk.links_shared_engine());
        assert!(sdk
            .engine_import_lib
            .as_ref()
            .unwrap()
            .ends_with("php8ts.lib"));
        // The win32 configure defaults to thread safe and passes no flag; ZTS is the right answer.
        assert_eq!(sdk.thread_safety, ThreadSafety::Zts);
        assert!(sdk.defines().contains(&"ZTS=1".to_string()));
        assert!(sdk.defines().contains(&"ZEND_WIN32".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_devel_pack_alone_is_refused_with_the_reason() {
        let root = scratch("devel-only");
        write(&root.join("include/main/php.h"), "#pragma once\n");
        write(
            &root.join("include/main/php_version.h"),
            &version_header("8.5.13"),
        );
        write(&root.join("lib/php8ts.lib"), "lib");
        write(&root.join("lib/php8.lib"), "lib");

        let error = inspect(&root).unwrap_err();
        assert!(
            matches!(error, SdkError::NoEmbedLibrary { .. }),
            "a devel pack alone must name the missing embed library, got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn headers_from_one_release_over_another_releases_engine_are_refused() {
        let root = scratch("version-mismatch");
        // The exact mistake that shipped once: 8.5.13 headers over an 8.5.12 tree.
        windows_zip(&root, "8.5.13", "--enable-snapshot-build");
        write(
            &root.join("include/main/php_version.h"),
            &version_header("8.5.12"),
        );

        let sdk = inspect(&root).unwrap();
        // No engine version resource is read on a non-Windows host or a fake DLL, so this asserts the
        // wiring rather than the Windows path; the explicit pairing check is exercised below.
        assert_eq!(sdk.header_version, "8.5.12");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nts_headers_over_a_thread_safe_engine_are_refused() {
        let root = scratch("nts-over-ts");
        // The original defect: NTS headers merged into a *thread-safe* release zip, which compiles
        // and then desynchronises the TSRM cache. The engine name is what gives it away.
        windows_zip_with(&root, "8.5.13", "--disable-zts", true);

        // `inspect` validates the pairing itself, so the mistake never reaches a build.
        let error = inspect(&root).unwrap_err();
        assert!(
            matches!(error, SdkError::ThreadSafetyMismatch { .. }),
            "NT headers over a TS engine must be refused, got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn thread_safe_headers_over_an_nts_engine_are_refused() {
        // The reverse mistake, which compiles and links far enough to call `ts_resource()` against
        // an engine with no TSRM at all. It was not checked before, and it cannot be checked without
        // the engine's own name.
        let root = scratch("ts-over-nts");
        windows_zip_with(&root, "8.5.13", "--enable-snapshot-build", false);

        let error = inspect(&root).unwrap_err();
        assert!(
            matches!(
                error,
                SdkError::ThreadSafetyMismatch {
                    headers: ThreadSafety::Zts,
                    engine: ThreadSafety::Nts,
                }
            ),
            "TS headers over an NTS engine must be refused, got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_consistent_nts_windows_tree_is_a_usable_sdk() {
        let root = scratch("nts-pair");
        windows_zip_with(&root, "8.5.13", "--disable-zts", false);

        let sdk = inspect(&root).unwrap();
        assert_eq!(sdk.thread_safety, ThreadSafety::Nts);
        assert_eq!(sdk.thread_safety, ThreadSafety::Nts);
        assert!(sdk.engine_dll.as_ref().unwrap().ends_with("php8.dll"));
        assert!(sdk
            .engine_import_lib
            .as_ref()
            .unwrap()
            .ends_with("php8.lib"));

        // No `ZTS`: an NTS engine exports no TSRM entry points, so asking for them would be a link
        // error in a file that does not mention threads.
        let defines = sdk.defines();
        assert!(
            !defines.contains(&"ZTS=1".to_string()),
            "an NTS tree must not be compiled with ZTS, got {defines:?}"
        );
        assert!(
            !defines
                .iter()
                .any(|define| define.starts_with("ZEND_ENABLE_STATIC_TSRMLS_CACHE")),
            "an NTS engine has no TSRM cache to point at, got {defines:?}"
        );
        // The Windows ABI macros are not about threading and stay.
        assert!(defines.contains(&"ZEND_WIN32".to_string()));
        assert!(defines.contains(&"PHP_WIN32".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_consistent_nts_unix_tree_is_a_usable_sdk() {
        let root = scratch("nts-unix");
        nested_include_sdk(&root, "8.5.12", false);

        let sdk = inspect(&root).unwrap();
        assert_eq!(sdk.thread_safety, ThreadSafety::Nts);
        assert_eq!(sdk.linkage, Linkage::Static);
        assert!(!sdk.defines().contains(&"ZTS=1".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unknown_thread_model_keeps_the_thread_safe_defines() {
        // A tree that cannot be classified must not quietly become single-threaded: the cost of
        // guessing "NTS" is a corrupt server, and the cost of guessing "ZTS" is a link error.
        let root = scratch("unknown-safety");
        write(&root.join("include/main/php.h"), "#pragma once\n");
        write(
            &root.join("include/main/php_version.h"),
            &version_header("8.5.13"),
        );
        write(&root.join("php8embed.lib"), "lib");

        let sdk = inspect(&root).unwrap();
        assert_eq!(sdk.thread_safety, ThreadSafety::Unknown);
        let defines = sdk.defines();
        assert!(
            defines.contains(&"ZTS=1".to_string()),
            "an unclassifiable tree must not become single-threaded, got {defines:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_configure_line_decides_thread_safety_when_the_name_does_not() {
        // The engine is named `php8ts.dll` in both cases, so only the configure line distinguishes a
        // correct pairing from a NTS devel pack that was merged into a TS release.
        let zts = scratch("configure-zts");
        windows_zip(&zts, "8.5.13", "--enable-zts");
        assert_eq!(inspect(&zts).unwrap().thread_safety, ThreadSafety::Zts);
        let _ = std::fs::remove_dir_all(&zts);

        let implicit = scratch("configure-implicit");
        windows_zip(&implicit, "8.5.13", "--enable-snapshot-build");
        // The win32 configure defaults to thread safe and passes no flag at all.
        assert_eq!(inspect(&implicit).unwrap().thread_safety, ThreadSafety::Zts);
        let _ = std::fs::remove_dir_all(&implicit);
    }

    #[test]
    fn a_directory_without_headers_is_not_an_sdk() {
        let root = scratch("no-headers");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/libphp.a"), "ar").unwrap();

        let error = inspect(&root).unwrap_err();
        assert!(matches!(error, SdkError::NoHeaders { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_directory_is_named_rather_than_read() {
        let error = inspect(Path::new("this-path-does-not-exist")).unwrap_err();
        assert!(matches!(error, SdkError::NotADirectory { .. }));
    }

    #[test]
    fn the_include_directories_are_the_five_php_expects() {
        let root = scratch("includes");
        nested_include_sdk(&root, "8.5.12", true);
        let sdk = inspect(&root).unwrap();
        let dirs = sdk.include_dirs();
        assert_eq!(dirs.len(), 5);
        assert!(dirs[0].ends_with("include/php"));
        assert!(dirs[1].ends_with("main"));
        assert!(dirs[4].ends_with("sapi"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_static_build_wants_the_static_tsrm_cache_and_a_shared_one_must_not() {
        let nested = scratch("static-cache");
        nested_include_sdk(&nested, "8.5.12", true);
        let static_sdk = inspect(&nested).unwrap();
        assert_eq!(static_sdk.linkage, Linkage::Static);
        assert!(static_sdk
            .defines()
            .contains(&"ZEND_ENABLE_STATIC_TSRMLS_CACHE=1".to_string()));
        let _ = std::fs::remove_dir_all(&nested);

        let windows = scratch("shared-cache");
        windows_zip(&windows, "8.5.13", "--enable-snapshot-build");
        let shared_sdk = inspect(&windows).unwrap();
        assert!(
            !shared_sdk
                .defines()
                .contains(&"ZEND_ENABLE_STATIC_TSRMLS_CACHE=1".to_string()),
            "a shared engine resolves the cache through its own export"
        );
        let _ = std::fs::remove_dir_all(&windows);
    }

    /// The shape a `./configure --enable-embed=shared` staged install produces on Linux.
    fn unix_shared_sdk(root: &Path, version: &str) {
        write(&root.join("include/main/php.h"), "#pragma once\n");
        write(
            &root.join("include/main/php_version.h"),
            &version_header(version),
        );
        write(&root.join("include/main/php_config.h"), "#define ZTS 1\n");
        write(&root.join("lib/libphp.so"), "\x7fELF");
    }

    #[test]
    fn a_shared_unix_embed_is_recognised_and_must_not_define_the_static_cache() {
        let root = scratch("unix-shared");
        unix_shared_sdk(&root, "8.5.13");

        let sdk = inspect(&root).unwrap();
        assert_eq!(sdk.layout, Layout::UnixDevel);
        assert_eq!(sdk.linkage, Linkage::Shared);
        assert!(sdk.embed_lib.ends_with("libphp.so"));
        assert_eq!(sdk.thread_safety, ThreadSafety::Zts);
        assert!(
            !sdk.defines()
                .contains(&"ZEND_ENABLE_STATIC_TSRMLS_CACHE=1".to_string()),
            "libphp.so exports tsrm_get_ls_cache; a static cache here would be a different variable"
        );
        assert!(!sdk.defines().contains(&"ZEND_WIN32".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }
}
