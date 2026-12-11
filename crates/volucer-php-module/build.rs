//! Build `volucer_php` (`.so`/`.dll`/`.dylib`): the loadable PHP module.
//!
//! # Why this crate needs its own build script
//!
//! [`volucer-php-ffi`](../volucer-php-ffi) already compiles the C shim and links the engine, so the
//! module crate's build script has only one job: **refuse a linkage that cannot work in a shared
//! object**, at build time rather than at an operator's first request.
//!
//! That refusal is the result of measurement, not caution. Three probes were run before this crate
//! existed:
//!
//! 1. **A Rust `cdylib` exports only its own `#[no_mangle]` items.** A statically linked C object's
//!    symbols never reach the dynamic symbol table: `nm -D --defined-only` reported exactly one
//!    export, and the same held on Windows. A PHP extension loaded into that process cannot resolve
//!    `_emalloc_80`, so `extension=` and `dl()` fail — or, worse, the process aborts at load time.
//! 2. **`--export-dynamic` does not fix it.** rustc also passes a `local: *` version script for
//!    `cdylib`, which wins. A second version script re-exporting everything works with rust-lld but
//!    **fails on GNU ld** (`anonymous version tag cannot be combined with other version tags`), so it
//!    is a linker-dependent trick rather than a build.
//! 3. **A `cdylib` that links a *shared* engine is clean.** The module exports only its own ABI,
//!    the engine appears as `NEEDED`, and an extension resolves against it when the host loads the
//!    module with `RTLD_GLOBAL`. Measured both ways: `RTLD_LOCAL` gives
//!    `undefined symbol: engine_value`, `RTLD_GLOBAL` succeeds.
//!
//! So a static SDK is refused here. That is the opposite of the decision in `volucer-php-ffi`, whose
//! *executable* host wants a static engine — an executable exports symbols when told to, a shared
//! object's export table is already fixed. Same engine, different container, different answer.
//!
//! # Stub mode
//!
//! Without `PHP_SDK_PATH` this crate still builds a real shared object. It reports
//! `linked: false` from `vm_identity()` and every call returns `VM_ERR_NO_ENGINE`, so a host can be
//! developed and tested against a module that says it has no engine instead of silently succeeding.

use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-env-changed=PHP_SDK_PATH");
    println!("cargo::rustc-check-cfg=cfg(php_linked)");

    let Some(root) = std::env::var_os("PHP_SDK_PATH").map(PathBuf::from) else {
        println!("cargo::warning=volucer-php-module built without PHP_SDK_PATH: stub module");
        return;
    };

    let Ok(sdk) = volucer_php_sdk::inspect(&root) else {
        // `volucer-php-ffi`'s build script sees the same variable and panics with the detailed
        // reason, so this arm only has to avoid a second, less useful message.
        return;
    };
    sdk.validate().unwrap_or_else(|err| {
        panic!(
            "PHP_SDK_PATH={} is set but unusable for the module: {err}",
            root.display()
        )
    });

    // The one check this crate adds. See the module docs for the three probes behind it.
    if !sdk.links_shared_engine() {
        panic!(
            "PHP_SDK_PATH={} is a static PHP engine ({:?}), which cannot back a loadable module.\n\
             \n\
             A Rust `cdylib` exports only its own symbols, so a statically linked engine would be \
             invisible to PHP extensions loaded later: `extension=` and `dl()` would fail to resolve \
             `_emalloc_80` and friends. `-Wl,--export-dynamic` does not help (rustc's own `local: *` \
             version script overrides it) and a second version script is rejected by GNU ld.\n\
             \n\
             Build a shared engine instead: ./configure --enable-embed=shared --enable-zts, then \
             point PHP_SDK_PATH at the staged install. See scripts/build-php-sdk.sh shared.",
            sdk.root.display(),
            sdk.linkage
        );
    }
    if !sdk.thread_safety.is_zts() {
        panic!(
            "{} is not a ZTS PHP build ({:?}); a module serves concurrent requests and requires \
             thread safety",
            root.display(),
            sdk.thread_safety
        );
    }

    println!(
        "cargo::warning=volucer-php-module linking shared PHP {} from {}",
        sdk.header_version,
        sdk.root.display()
    );
    println!(
        "cargo::rustc-env=VOLUCER_PHP_VERSION={}",
        sdk.header_version
    );
    println!("cargo::rustc-cfg=php_linked");

    // The module is a shared object loaded from a plugin package, so the engine beside it must be
    // found relative to the module rather than through the process's default library path. On
    // ELF/Mach-O that is an rpath of `$ORIGIN`; on Windows the DLL searches its own directory first,
    // so no link argument is needed.
    if cfg!(target_os = "linux") {
        println!("cargo::rustc-link-arg=-Wl,-rpath,$ORIGIN");
    } else if cfg!(target_os = "macos") {
        println!("cargo::rustc-link-arg=-Wl,-rpath,@loader_path");
    }
}
