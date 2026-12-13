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
//!    `_emalloc_80`, so `extension=` and `dl()` fail â€” or, worse, the process aborts at load time.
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
//! *executable* host wants a static engine â€” an executable exports symbols when told to, a shared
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
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=tests/fixtures/volucer_probe.c");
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

    build_probe_extension(&sdk);
}

/// Compile the test fixture extension into `OUT_DIR`, and tell the suite where it is.
///
/// Here rather than in the test, for one reason: `cc` reads cargo's build-script environment
/// (`OPT_LEVEL`, `TARGET`, `HOST`), so invoking it from a test — which runs without that environment —
/// fails with `environment variable OPT_LEVEL not defined`. A build script has exactly the variables it
/// wants, and this one already knows the SDK the module was compiled against, so the fixture is
/// guaranteed to be built for the same engine rather than for whatever a test session could find.
///
/// A failure is a warning, not an error: the suite reports its own skip, and `VOLUCER_REQUIRE_PHP`
/// turns that into a failure where an engine was demanded. Making it fatal here would mean a
/// contributor with a working engine but no C compiler could not run *any* of this crate's tests.
fn build_probe_extension(sdk: &volucer_php_sdk::Sdk) {
    let source = PathBuf::from("tests/fixtures/volucer_probe.c");
    println!("cargo::rerun-if-changed={}", source.display());
    if !source.is_file() {
        println!(
            "cargo::warning=the extension-crash fixture is missing at {}",
            source.display()
        );
        return;
    }

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    // The fixture is compiled with `cc` and then linked by hand, because `cc::Build` only ever creates
    // *static* archives — `shared_flag` is deprecated and does nothing. A PHP extension is a shared
    // object, so the two steps are separate: one object file, then a link that names the engine's import
    // library so the extension resolves Zend symbols against the engine rather than bundling them.
    let mut build = cc::Build::new();
    build
        .file(&source)
        .out_dir(&out_dir)
        // `COMPILE_DL_*` is what makes the extension export `get_module`, the symbol PHP looks for.
        // Without it the build succeeds and loading fails, which is the least useful combination.
        .define("COMPILE_DL_VOLUCER_PROBE", None)
        .warnings(false)
        .extra_warnings(false);
    for define in sdk.defines() {
        match define.split_once('=') {
            Some((key, value)) => build.define(key, Some(value)),
            None => build.define(&define, None),
        };
    }
    for dir in sdk.include_dirs() {
        build.include(dir);
    }
    // C17 for the same reason the shim pins it: PHP's headers are C17, and a compiler defaulting to C23
    // rejects several of their constructs.
    if !cfg!(target_env = "msvc") {
        build.std("gnu17");
        build.define("_GNU_SOURCE", None);
    }
    build.compile("volucer_probe_object");

    // `cc` names object files `<hash>-<stem>.o`, so the one to link is found rather than guessed.
    let object = std::fs::read_dir(&out_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("-volucer_probe.o") || name == "volucer_probe.o")
        });
    let Some(object) = object else {
        println!("cargo::warning=the extension-crash fixture produced no object file");
        return;
    };

    // PHP resolves `extension=volucer_probe` to a platform-specific file name, and the two platforms
    // disagree: Windows wants `php_<name>.dll`, Unix wants plain `<name>.so` with no `lib` or `php_`
    // prefix. Measured — the first version wrote `libphp_volucer_probe.so` on Linux and the engine
    // reported "Unable to load dynamic library 'volucer_probe'", listing the two names it had tried.
    let output = if cfg!(windows) {
        out_dir.join("php_volucer_probe.dll")
    } else if cfg!(target_os = "macos") {
        out_dir.join("volucer_probe.so")
    } else {
        out_dir.join("volucer_probe.so")
    };

    // The linker is whatever `cc` decided on, and its environment must come with it: `cc` sets up
    // MSVC's `LIB`/`INCLUDE`/`PATH` for its own invocations, and a bare `Command::new` inherits none of
    // it, so `link.exe` would fail to find the CRT. `to_command` is the supported way to get that.
    let linker = build.get_compiler();
    let mut link = linker.to_command();
    // The link's own diagnostics are the only way to know *why* a fixture failed to build, and this
    // message is the difference between a skip that explains itself and one that does not.
    link.stderr(std::process::Stdio::inherit());

    if cfg!(target_env = "msvc") {
        // `cl` is a driver, not a linker: it infers a DLL from `/LD`, and it refuses to write an object
        // file whose name does not match `-Fo`. A bare `.o` handed to `cl` is treated as a source file,
        // which fails with `D8003 missing source file name`. Copying it to a `.obj` in the working
        // directory is the smallest thing that satisfies both rules.
        let work = std::env::temp_dir().join(format!("volucer-probe-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).expect("create the link directory");
        let object_obj = work.join("volucer_probe.obj");
        if let Err(err) = std::fs::copy(&object, &object_obj) {
            println!("cargo::warning=could not stage the fixture object: {err}");
            return;
        }
        link.arg("/nologo").arg("/LD").arg(&object_obj);
        link.arg(format!("/Fe:{}", output.display()));
        link.arg("/link");
        for dir in [
            sdk.root.join("dev"),
            sdk.root.join("lib"),
            sdk.lib_dir.clone(),
        ] {
            if dir.is_dir() {
                link.arg(format!("/LIBPATH:{}", dir.display()));
            }
        }
        // The engine's import library, named rather than implied. Without it the link fails on
        // `__imp__emalloc` and friends — the Zend API symbols an extension is *supposed* to resolve
        // against the engine at run time. Measured, not assumed: the first attempt omitted it.
        if let Some(import_lib) = &sdk.engine_import_lib {
            if let Some(stem) = import_lib.file_stem().and_then(|stem| stem.to_str()) {
                link.arg(format!("{stem}.lib"));
            }
        }
        // PHP's own static dependencies (ICU, OpenSSL, libsodium, ...) are pulled in by the engine's
        // import library only as imports, so a test extension does not need the closure here.
        link.current_dir(&work);
        let status = link.status();
        let rendered: Vec<String> = link
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let _ = std::fs::remove_dir_all(&work);
        finish(linker.path(), &object, &output, status, &rendered.join(" "));
        return;
    }

    link.arg("-shared").arg(&object).arg("-o").arg(&output);
    let status = link.status();
    let rendered: Vec<String> = link
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    finish(linker.path(), &object, &output, status, &rendered.join(" "));
}

/// Report whether the fixture linked, and publish its path when it did.
fn finish(
    linker: &std::path::Path,
    object: &std::path::Path,
    output: &std::path::Path,
    status: std::io::Result<std::process::ExitStatus>,
    args: &str,
) {
    match status {
        Ok(status) if status.success() && output.is_file() => {
            println!("cargo::rustc-env=VOLUCER_PROBE_EXTENSION={}", output.display());
        }
        Ok(status) => println!(
            "cargo::warning=the extension-crash fixture did not link ({status}); command: {} {args} (object {}, output {})",
            linker.display(),
            object.display(),
            output.display()
        ),
        Err(err) => println!(
            "cargo::warning=the extension-crash fixture could not be linked ({err}); the suite will skip"
        ),
    }
}
