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
    // Both threading models can back a module:
    // - ZTS for `embedded_language` (several lanes in one process);
    // - NTS for `embedded_prefork` (one interpreter per forked worker process).
    // The host selects the matching loader by backend kind, so the module itself does not need to
    // refuse NTS here.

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
    // **A development fallback, appended rather than substituted.** `@loader_path`/`$ORIGIN` describe
    // the *installed* layout, where the engine is copied beside the module — so a freshly built
    // `target/release/libvolucer_php.dylib` finds nothing, because the engine is still in the SDK.
    // Measured on macOS, with the shipped rpath only:
    //
    //     dlopen(...): Library not loaded: '@rpath/libphp.dylib'
    //       Reason: tried: '.../target/release/libphp.dylib' (no such file), ...
    //
    // The Linux equivalent is the `error while loading shared libraries` / exit 127 the engine CI job
    // works around with `LD_LIBRARY_PATH`, which "reads like a missing test rather than a missing
    // search path". Naming the SDK directory here makes `direct_load` and the suites run with no
    // environment set up, and costs nothing at deployment: the loader tries `@loader_path` first, and
    // a build-machine path that does not exist on the server is simply another miss.
    if let Some(dir) = sdk.root.join("lib").to_str() {
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            println!("cargo::rustc-link-arg=-Wl,-rpath,{dir}");
        }
    }

    build_fixture_extension(
        &sdk,
        &Fixture {
            source: "tests/fixtures/volucer_probe.c",
            stem: "volucer_probe",
            file_name: if cfg!(windows) {
                "php_volucer_probe.dll"
            } else {
                "volucer_probe.so"
            },
            compile_dl: "COMPILE_DL_VOLUCER_PROBE",
        },
        "VOLUCER_PROBE_EXTENSION",
    );
    // The mismatch fixture's *purpose* is to be refused, so the suite that uses it needs to know the
    // file exists but never needs it to load. Building it the same way is what guarantees it is a real
    // extension rather than a text file PHP would reject for the wrong reason.
    build_fixture_extension(
        &sdk,
        &Fixture {
            source: "tests/fixtures/volucer_mismatch.c",
            stem: "volucer_mismatch",
            file_name: if cfg!(windows) {
                "php_volucer_mismatch.dll"
            } else {
                "volucer_mismatch.so"
            },
            compile_dl: "COMPILE_DL_VOLUCER_MISMATCH",
        },
        "VOLUCER_MISMATCH_EXTENSION",
    );
}

/// A fixture extension to build: its source file and the stem PHP will know it by.
struct Fixture {
    /// The `.c` file under `tests/fixtures`.
    source: &'static str,
    /// The module name, which is what `extension=` names and what the link output is called after.
    stem: &'static str,
    /// The file name the built shared object must have.
    ///
    /// PHP resolves `extension=<stem>` to a platform-specific name, and the two platforms disagree:
    /// Windows wants `php_<stem>.dll`, Unix wants plain `<stem>.so` with no `lib` or `php_` prefix, on
    /// macOS as well. Measured — the first version wrote `libphp_volucer_probe.so` on Linux and the
    /// engine reported "Unable to load dynamic library", listing the two names it had tried.
    file_name: &'static str,
    /// The `COMPILE_DL_*` macro that makes the extension export `get_module`, the symbol PHP looks
    /// for. Without it the build succeeds and loading fails, which is the least useful combination.
    compile_dl: &'static str,
}

/// Compile the test fixtures into `OUT_DIR`, and tell the suite where they are.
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
fn build_fixture_extension(sdk: &volucer_php_sdk::Sdk, fixture: &Fixture, env_var: &str) {
    let source = PathBuf::from(fixture.source);
    println!("cargo::rerun-if-changed={}", source.display());
    if !source.is_file() {
        println!(
            "cargo::warning=the {} fixture is missing at {}",
            fixture.stem,
            source.display()
        );
        return;
    }

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    // The fixture is compiled with `cc` and then linked by hand, because `cc::Build` only ever creates
    // *static* archives — `shared_flag` is deprecated and does nothing. A PHP extension is a shared
    // object, so the two steps are separate: one object file, then a link that names the engine's import
    // library so the extension resolves Zend symbols against the engine rather than bundling them.
    //
    // **The linker version is pinned to the engine's, and that is not cosmetic.** PHP reads
    // MajorLinkerVersion/MinorLinkerVersion from a module's PE header (`win32/winutil.c`,
    // `php_win32_image_compatible`) and refuses a module linked with a *newer* toolset than the core,
    // because VS 2015-2022 are forward compatible only. An image whose default toolset is newer than
    // the engine's therefore produces an extension that cannot load at all — measured as
    // "Can't load module ... as it's linked with 14.52, but the core is linked with 14.44".
    //
    // So the toolset directory is chosen by reading the engine's own PE header rather than by taking
    // whatever `cc` defaults to, which also keeps the fixture correct on whichever runner image is in
    // use instead of pinning the workflow to one.
    let engine_toolset = sdk
        .engine_dll
        .as_deref()
        .and_then(|dll| pe_linker_version(dll).map(|(major, minor, _)| (major, minor)));
    let toolset = engine_toolset.and_then(|(major, minor)| matching_msvc_toolset(major, minor));
    if let Some(version) = &toolset {
        println!(
            "cargo::warning=extension-crash fixture pinned to MSVC {version} by the engine's linker version"
        );
    }

    // **`VCToolsVersion` has to be in the process environment, not `build.env(...)`.**
    // `cc` discovers MSVC through `find-msvc-tools`, which reads the variable from cc's environment
    // snapshot; `Build::env` only reaches the child process, after the toolset has already been
    // chosen (cc-rs #1688). Measured on cc 1.14.0: a fixture built with `Build::env` still linked
    // with 14.44 while the 8.3.38 engine is 14.29. The guard restores the previous value, and runs
    // on every return path.
    let _pinned_toolset = toolset.as_ref().map(|version| {
        let previous = std::env::var_os("VCToolsVersion");
        std::env::set_var("VCToolsVersion", version);
        ToolsetEnv(previous)
    });

    let mut build = cc::Build::new();
    build
        .file(&source)
        .out_dir(&out_dir)
        // `COMPILE_DL_*` is what makes the extension export `get_module`, the symbol PHP looks for.
        // Without it the build succeeds and loading fails, which is the least useful combination.
        .define(fixture.compile_dl, None)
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
    build.compile(&format!("{}_object", fixture.stem));

    // `cc` names object files `<hash>-<stem>.o`, so the one to link is found rather than guessed.
    let object_suffix = format!("-{}.o", fixture.stem);
    let object_plain = format!("{}.o", fixture.stem);
    let object = std::fs::read_dir(&out_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&object_suffix) || name == object_plain)
        });
    let Some(object) = object else {
        println!(
            "cargo::warning=the {} fixture produced no object file",
            fixture.stem
        );
        return;
    };

    // PHP resolves `extension=volucer_probe` to a platform-specific file name, and the two platforms
    // disagree: Windows wants `php_<name>.dll`, Unix wants plain `<name>.so` with no `lib` or `php_`
    // prefix, on macOS as well. Measured — the first version wrote `libphp_volucer_probe.so` on Linux
    // and the engine reported "Unable to load dynamic library 'volucer_probe'", listing the two names
    // it had tried.
    let output = out_dir.join(fixture.file_name);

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
        let object_obj = work.join(format!("{}.obj", fixture.stem));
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
        finish(
            linker.path(),
            &object,
            &output,
            status,
            &rendered.join(" "),
            env_var,
        );
        return;
    }
    if cfg!(target_os = "macos") {
        // **A PHP extension on Darwin is a loadable *bundle*, not a shared library, and ld64 refuses
        // undefined symbols unless told otherwise.** Measured on an Intel Mac (macOS 12.7.6, Apple clang
        // 14): `-shared` produces `Mach-O 64-bit dynamically linked shared library`, while
        // `-bundle -undefined dynamic_lookup` produces `Mach-O 64-bit bundle` with the Zend symbols left
        // for the host to provide. The `dynamic_lookup` half is required because a bundle is *supposed*
        // to resolve `_emalloc_80` from the engine that loads it, and ld64 treats that as an error by
        // default. Without it the fixture does not link, and because a failed fixture is a warning
        // rather than an error, the suite would report a skip and `VOLUCER_REQUIRE_PHP` would turn it
        // into a failure that names no cause.
        link.arg("-bundle")
            .arg("-undefined")
            .arg("dynamic_lookup")
            .arg(&object)
            .arg("-o")
            .arg(&output);
    } else {
        link.arg("-shared").arg(&object).arg("-o").arg(&output);
    }
    let status = link.status();
    let rendered: Vec<String> = link
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    finish(
        linker.path(),
        &object,
        &output,
        status,
        &rendered.join(" "),
        env_var,
    );
}

/// Report whether the fixture linked, and publish its path when it did.
fn finish(
    linker: &std::path::Path,
    object: &std::path::Path,
    output: &std::path::Path,
    status: std::io::Result<std::process::ExitStatus>,
    args: &str,
    env_var: &str,
) {
    match status {
        Ok(status) if status.success() && output.is_file() => {
            // The path is published **relative to `OUT_DIR`**, and that is not tidiness. An absolute
            // path becomes an input to cargo's fingerprint through `rustc-env`, so a job that restores a
            // build cache from another machine reuses it and then looks for the fixture in a directory
            // that does not exist on this one — silently, because the suite then reports "not built" and
            // `VOLUCER_REQUIRE_PHP` turns it into a failure that names nothing. Measured on a
            // GitHub-hosted runner restoring a cache written on another host.
            let name = output
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            println!("cargo::rustc-env={env_var}={name}");
        }
        Ok(status) => println!(
            "cargo::warning=the {} fixture did not link ({status}); command: {} {args} (object {}, output {})",
            output
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default(),
            linker.display(),
            object.display(),
            output.display()
        ),
        Err(err) => println!(
            "cargo::warning=the {} fixture could not be linked ({err}); the suite will skip",
            output
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
    }
}

/// The `(major, minor, linker_minor_times_10)` from a PE image's optional header.
///
/// Read directly rather than by asking a tool: this is the same field PHP reads before it will load an
/// extension, and a build script that guesses at it produces an artifact the engine silently refuses.
/// Returns `None` for a file that is not a PE image, which is not an error — a Unix SDK has no such
/// header, and the caller then leaves `cc` to its default.
fn pe_linker_version(path: &std::path::Path) -> Option<(u16, u16, u16)> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let lfanew = u32::from_le_bytes(bytes.get(0x3c..0x40)?.try_into().ok()?) as usize;
    let coff = bytes.get(lfanew..lfanew + 4)?;
    if coff != b"PE\0\0" {
        return None;
    }
    // COFF file header is 20 bytes; the optional header starts after it, and MajorLinkerVersion is at
    // offset 2 within it.
    let optional = lfanew + 4 + 20;
    let major = u16::from(*bytes.get(optional + 2)?);
    let minor = u16::from(*bytes.get(optional + 3)?);
    Some((major, minor, minor))
}

/// Restores `VCToolsVersion` when the fixture build is over.
///
/// `cc` reads the variable from its environment snapshot during tool discovery, so it must stay
/// in the process environment until the compiler has been resolved — `Build::env` is too late.
struct ToolsetEnv(Option<std::ffi::OsString>);

impl Drop for ToolsetEnv {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => std::env::set_var("VCToolsVersion", previous),
            None => std::env::remove_var("VCToolsVersion"),
        }
    }
}

/// The version directory name of an installed MSVC toolset at or below `major.minor`.
///
/// Returns the directory *name* (for example `14.44.35207`) rather than a path, because that is what
/// `cc` can act on: it discovers MSVC through `find-msvc-tools`, which ignores `VCToolsInstallDir` and
/// honours `VCToolsVersion` from the process environment. Measured - the first attempt set the install
/// directory and the runner still linked with 14.52.
///
/// PHP accepts a module linked with an *older or equal* toolset than the core, so the newest toolset not
/// above the engine's is the best choice. `None` when none qualifies, in which case the build continues
/// with the default and the suite reports the failure rather than hiding it.
fn matching_msvc_toolset(major: u16, minor: u16) -> Option<String> {
    let roots = [
        r"C:\Program Files\Microsoft Visual Studio\2022\Enterprise\VC\Tools\MSVC",
        r"C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Tools\MSVC",
        r"C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Tools\MSVC",
        r"C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC",
        r"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC",
    ];
    let mut candidates: Vec<((u16, u16), String)> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // Directory names are `<major>.<minor>.<build>`, for example `14.44.35207`.
            let mut parts = name.split('.');
            let (Some(dir_major), Some(dir_minor)) = (parts.next(), parts.next()) else {
                continue;
            };
            let (Ok(dir_major), Ok(dir_minor)) =
                (dir_major.parse::<u16>(), dir_minor.parse::<u16>())
            else {
                continue;
            };
            if dir_major != major || dir_minor > minor {
                continue;
            }
            if entry.path().join("bin/Hostx64/x64").is_dir() {
                candidates.push(((dir_major, dir_minor), name.to_string()));
            }
        }
    }
    candidates.sort_by_key(|(version, _)| *version);
    candidates.pop().map(|(_, name)| name)
}
