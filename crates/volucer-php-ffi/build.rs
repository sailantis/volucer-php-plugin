//! Build the C shim and link it to a PHP embed SDK, when one is configured.
//!
//! Three build modes, and the difference between them is the point:
//!
//! - **`PHP_SDK_PATH` unset** â†’ stub mode. The crate compiles, exports the same API and every call
//!   returns [`Error::NoEngine`](crate::Error::NoEngine). Ordinary `cargo test` works on a machine
//!   with no PHP at all, which is what lets this repository stay contributor-friendly.
//! - **`PHP_SDK_PATH` set** â†’ the shim is compiled against that SDK's headers and linked to its
//!   engine.
//! - **`PHP_SDK_PATH` set but invalid** â†’ a build failure, not a silent fallback to stub mode. A
//!   test that skips is indistinguishable from a test that passed.
//!
//! The engine is linked with `--export-dynamic` (`-rdynamic`) on Unix. That is not a nicety: a
//! statically linked host exports no dynamic symbols at all by default, so a shared extension
//! loaded at run time cannot resolve `_emalloc_80` or any other engine symbol, and the process
//! aborts with `symbol lookup error` the moment `extension=` or `dl()` pulls one in. Verified
//! both ways.

use std::path::PathBuf;

use volucer_php_sdk::Sdk;

fn main() {
    println!("cargo::rerun-if-changed=shim/volucer_php.c");
    println!("cargo::rerun-if-changed=shim/volucer_php.h");
    println!("cargo::rerun-if-env-changed=PHP_SDK_PATH");
    println!("cargo::rustc-check-cfg=cfg(php_linked)");

    let Some(root) = std::env::var_os("PHP_SDK_PATH").map(PathBuf::from) else {
        println!("cargo::rustc-cfg=php_linked_stub");
        return;
    };

    // A configured-but-broken SDK is a hard error. The message has to name the file, the version,
    // or the thread-safety mismatch, because the linker's message for a missing archive names an
    // archive rather than the layout mistake.
    let sdk = match volucer_php_sdk::inspect(&root) {
        Ok(sdk) => sdk,
        Err(err) => panic!("PHP_SDK_PATH is set but unusable: {err}"),
    };
    // Every SDK this crate can link is thread safe. An NTS engine cannot run the per-thread
    // lifecycle this shim implements, and accepting one would produce a wrapper that compiles and
    // then serialises or corrupts requests.
    if !sdk.thread_safety.is_zts() {
        panic!(
            "{} is not a ZTS PHP build ({:?}); volucer-php-ffi requires thread safety",
            root.display(),
            sdk.thread_safety
        );
    }
    println!(
        "cargo::warning=volucer-php-ffi linking PHP {} from {} ({:?}/{:?})",
        sdk.header_version,
        sdk.root.display(),
        sdk.layout,
        sdk.linkage
    );

    compile_shim(&sdk);
    link_engine(&sdk);

    println!("cargo::rustc-cfg=php_linked");
    println!(
        "cargo::rustc-env=VOLUCER_PHP_VERSION={}",
        sdk.header_version
    );
    println!(
        "cargo::rustc-env=VOLUCER_PHP_MODULE_API={}",
        sdk.module_api
            .map(|api| api.to_string())
            .unwrap_or_default()
    );
}

fn compile_shim(sdk: &Sdk) {
    let mut build = cc::Build::new();
    build
        .file("shim/volucer_php.c")
        .warnings(false)
        .extra_warnings(false);

    // **Pin the C standard, because the compiler's default is not a stable input.**
    //
    // GCC 15 defaults to `-std=gnu23`, and C23 turns three things this shim used to do — each legal
    // and unremarkable in C17, each a hard error in C23 — into build failures:
    //
    //   * tentative definitions of thread-locals (`ZEND_TLS`) declared in two places,
    //   * `php_module_startup` stored in a field typed `int (*)(sapi_module_struct *)` when its real
    //     type is `zend_result (*)(sapi_module_struct *, zend_module_entry *)`,
    //   * `php_call_shutdown_functions`/`php_free_shutdown_functions` called without their header,
    //     which C23 no longer accepts as an implicit declaration.
    //
    // All three are fixed in the shim. This pin is not what makes that build succeed; it keeps the
    // *inputs* fixed, so the same source compiles identically on GCC 14 (C17 by default), GCC 15 (C23
    // by default), clang and MSVC. PHP's own headers are C17 throughout and its build system assumes
    // no more, which is the honest ceiling for this shim.
    if !cfg!(target_env = "msvc") {
        build.std("gnu17");
    }

    for dir in sdk.include_dirs() {
        build.include(dir);
    }
    for define in sdk.defines() {
        let (key, value) = match define.split_once('=') {
            Some((key, value)) => (key.to_string(), Some(value.to_string())),
            None => (define, None),
        };
        match value {
            Some(value) => build.define(&key, Some(value.as_str())),
            None => build.define(&key, None),
        };
    }

    // PHP's headers use GNU extensions (memrchr, mempcpy). Without this, glibc's
    // <string.h> does not declare them and Zend's own headers fail to compile.
    if !cfg!(windows) {
        build.define("_GNU_SOURCE", None);
    }

    build.compile("volucer_php_shim");
}

fn link_engine(sdk: &Sdk) {
    println!("cargo::rustc-link-search=native={}", sdk.lib_dir.display());

    // A shared engine is linked by name and found at run time; a static archive is pulled into this
    // binary.
    if sdk.links_shared_engine() {
        if let Some(dll) = &sdk.engine_dll {
            // Windows: php8embed.lib is a small static archive whose objects import the engine from
            // php8ts.dll; the engine's own dependencies are DLLs beside it, not link inputs.
            println!("cargo::rustc-link-lib=static=php8embed");
            // The import library is not beside the DLL: windows.php.net puts it in `dev/` and
            // `lib/`. Asking the linker without those paths fails with "cannot open php8ts.lib",
            // which reads like a missing SDK rather than a missing search path.
            if let Some(import_lib) = &sdk.engine_import_lib {
                if let Some(dir) = import_lib.parent() {
                    println!("cargo::rustc-link-search=native={}", dir.display());
                }
            }
            println!("cargo::rustc-link-lib=dylib=php8ts");
            if let Some(dir) = dll.parent() {
                println!("cargo::rustc-link-arg=/LIBPATH:{}", dir.display());
            }
            link_windows_system_libs(&sdk.lib_dir);
            return;
        }
        // Unix: `libphp.so`. The file name is not necessarily `php`, so ask the linker for the
        // actual stem rather than assuming.
        if let Some(stem) = sdk.embed_lib.file_stem().and_then(|s| s.to_str()) {
            let stem = stem.strip_prefix("lib").unwrap_or(stem);
            println!("cargo::rustc-link-lib=dylib={stem}");
        }
        if cfg!(target_os = "macos") {
            link_macos_shared(&sdk.lib_dir);
        } else {
            link_linux_shared(&sdk.lib_dir);
            link_unix_system_libs();
        }
        return;
    }

    // Static archive. libphp.a is one big archive with internal circular references between PHP's
    // own objects, so the whole archive is pulled in rather than searched once.
    println!("cargo::rustc-link-lib=static=php");
    link_unix_system_libs();
}

/// The link arguments a **shared** engine needs on macOS, and they are much fewer than on Linux.
///
/// Measured, because the naive port failed:
///
/// ```text
/// error: linking with `cc` failed: exit status: 1
///   = note: ld: library not found for -lssl
/// ```
///
/// The `-lssl -lcrypto -lsqlite3 -lz -lonig` list that Linux needs is unnecessary here and actively
/// wrong: against `libphp.dylib` those libraries are already named in the engine's own load commands,
/// so an object that only calls Zend symbols links with `-lphp` alone. Verified by linking a probe
/// with nothing but `-lphp` and inspecting `otool -L`: the result names `@rpath/libphp.dylib` and
/// `libSystem`, and no undefined symbol remains. The libraries themselves also live under
/// `/opt/local/libexec/openssl3/lib` and `/opt/local/lib`, which ld64 does not search, so keeping the
/// list would mean adding MacPorts prefixes for no benefit.
///
/// What *is* needed is a run-time search path: the engine's `install_name` is `@rpath/libphp.dylib`,
/// and this crate's tests and examples link it as a dylib. Without an rpath they fail to start with
/// `dyld: Library not loaded` — the macOS form of the `LD_LIBRARY_PATH` failure recorded for Linux.
fn link_macos_shared(lib_dir: &std::path::Path) {
    println!("cargo::rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
}

/// The same run-time search path for an ELF build, which needs it for the opposite reason: the CI
/// job sets `LD_LIBRARY_PATH` because there is no rpath, and a test binary that cannot find
/// `libphp.so` exits 127 with a message that reads like a missing test.
fn link_linux_shared(lib_dir: &std::path::Path) {
    println!("cargo::rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
}

/// The libraries a static `libphp.a` still needs from the system.
///
/// `onig` matters: Debian's `libonig-dev` ships only `libonig.so`, so a static PHP build's
/// `ext/mbstring/php_mbregex.o` leaves ~56 `onig_*` symbols unresolved. Linking it is required,
/// and it is a run-time dependency rather than a link-only one.
fn link_unix_system_libs() {
    // **Where those libraries live is platform-specific.** Linux distributions put them in the
    // default search path; on macOS the system provides only `sqlite3`, `z` and the stubs for `m`,
    // `pthread` and `dl`, while `ssl`, `crypto` and `onig` come from MacPorts, which ld64 does not
    // search. Measured: without these two paths a link against a static engine fails on `-lonig`,
    // and OpenSSL 3 lives under `libexec` rather than `lib`.
    if cfg!(target_os = "macos") {
        for dir in ["/opt/local/libexec/openssl3/lib", "/opt/local/lib"] {
            if std::path::Path::new(dir).is_dir() {
                println!("cargo::rustc-link-search=native={dir}");
            }
        }
    }
    for lib in [
        "ssl", "crypto", "sqlite3", "z", "onig", "m", "pthread", "dl",
    ] {
        println!("cargo::rustc-link-lib=dylib={lib}");
    }
    // A static host must export the engine's symbols to the dynamic symbol table, or a shared
    // extension loaded later cannot resolve anything from it. See the module docs.
    //
    // **The spelling is not portable.** ld64 rejects the GNU form outright — measured on an Intel Mac
    // with macOS 12.7.6 and Apple clang 14:
    //
    //     ld: unknown option: --export-dynamic
    //
    // so a build that passed only the GNU flag could not link on macOS at all, and the error named a
    // linker option rather than the crate. Darwin's equivalent is `-export_dynamic`.
    if cfg!(target_os = "macos") {
        println!("cargo::rustc-link-arg=-Wl,-export_dynamic");
    } else {
        println!("cargo::rustc-link-arg=-Wl,--export-dynamic");
    }
}

fn link_windows_system_libs(lib_dir: &std::path::Path) {
    // MSVC's link.exe resolves circular dependencies between archives across passes, so linking
    // every archive the SDK ships is simpler and more robust than maintaining a name map for PHP's
    // static dependency set.
    if let Ok(entries) = std::fs::read_dir(lib_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("lib") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // The embed archive and the engine import library are linked explicitly.
            if stem.eq_ignore_ascii_case("php8embed") || stem.eq_ignore_ascii_case("php8ts") {
                continue;
            }
            println!("cargo::rustc-link-lib=static={stem}");
        }
    }
    for lib in [
        "ws2_32", "advapi32", "user32", "ole32", "shell32", "bcrypt", "crypt32",
    ] {
        println!("cargo::rustc-link-lib={lib}");
    }
}
