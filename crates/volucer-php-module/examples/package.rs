//! Assemble a plugin package from a build, and write the manifest from what was built.
//!
//! ```text
//! cargo run -p volucer-php-module --example package -- out/php-8.5.13
//! ```
//!
//! # Why this exists rather than a `plugin.toml` kept in the repository
//!
//! Every number in a manifest is a fact about a **specific build**, and each one has a way of being
//! wrong when written by hand:
//!
//! - `runtime` and `zend_module_api` come from the headers. A package assembled from an SDK other
//!   than the one it claims installs cleanly and then fails inside an extension, because the two
//!   builds' module APIs are not interchangeable. Reading them from the same headers the build
//!   compiled against is the only way those numbers cannot drift.
//! - The artifact list comes from the files that were actually built. A manifest that names
//!   `volucer_php.so` on Windows is wrong in a way nothing catches until an operator runs it.
//! - The **engine closure** is not guessable. `php8ts.dll` imports ICU, OpenSSL, libsodium and a
//!   dozen more; a package that copies only the engine fails to load on a machine without PHP
//!   installed, and works on the machine that built it. This copies what the engine actually needs.
//!
//! # What it does
//!
//! 1. Finds the SDK, refusing a tree that cannot be linked.
//! 2. Copies the module and the engine.
//! 3. Copies the engine's dependency closure, on Windows by asking `deplister` if it is present and
//!    otherwise by copying the sibling DLLs, which is what a `windows.php.net` tree is arranged as.
//! 4. Writes `plugin.toml` from the SDK's own report.
//! 5. Verifies the result, so a package that does not describe itself is a build failure rather than
//!    a thing an operator discovers.
//!
//! Step 5 is the point. Emitting a manifest is cheap; emitting one that matches the binary is what
//! this is for.

use std::path::{Path, PathBuf};

use volucer_php_sdk::{Linkage, Sdk, ThreadSafety};

fn main() {
    if let Err(err) = run() {
        eprintln!("package: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let out = args.next().map(PathBuf::from).ok_or_else(|| {
        "usage: package <out-dir> [--module <path>] [--host <path>] [--config-file <path>]"
            .to_string()
    })?;
    let mut module_override = None;
    let mut host_override = None;
    let mut threading_override = None;
    let mut config_file = None;
    let mut extension_dir = None;
    let mut engine_link = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--module") => {
                module_override = args.next().map(PathBuf::from);
            }
            Some("--host") => {
                host_override = args.next().map(PathBuf::from);
            }
            Some("--threading") => {
                let value = args
                    .next()
                    .ok_or_else(|| "--threading needs zts or nts".to_string())?;
                match value.to_str() {
                    Some("zts" | "nts") => threading_override = value.to_str().map(str::to_string),
                    _ => return Err("--threading needs zts or nts".to_string()),
                }
            }
            Some("--config-file" | "--ini") => {
                config_file = args.next().and_then(|v| v.to_str().map(str::to_string));
            }
            Some("--extension-dir") => {
                extension_dir = args.next().and_then(|v| v.to_str().map(str::to_string));
            }
            Some("--engine-link") => {
                engine_link = args.next().and_then(|v| v.to_str().map(str::to_string));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }

    // 1. The SDK the build used. `PHP_SDK_PATH` is what `volucer-php-module`'s own build script reads,
    //    so a package built here describes the module built against the same tree.
    let root = std::env::var_os("PHP_SDK_PATH")
        .map(PathBuf::from)
        .ok_or_else(|| {
            "PHP_SDK_PATH is not set; name the SDK tree the module was built against".to_string()
        })?;
    let sdk =
        volucer_php_sdk::inspect(&root).map_err(|err| format!("{}: {err}", root.display()))?;

    if sdk.linkage != Linkage::Shared {
        return Err(format!(
            "{} is a {} SDK, and a package ships a shared engine the module finds beside it; \
             a static build exports only the module's own symbols, so an extension cannot resolve \
             against it",
            root.display(),
            match sdk.linkage {
                Linkage::Shared => "shared",
                Linkage::Static => "static",
            }
        ));
    }
    let sdk_threading = sdk.thread_safety.as_str();
    if let Some(requested) = threading_override.as_deref() {
        if requested != sdk_threading {
            return Err(format!(
                "{} is {sdk_threading}, and --threading {requested} was requested",
                root.display()
            ));
        }
    }
    if sdk.thread_safety == ThreadSafety::Unknown {
        return Err(format!(
            "{} does not say whether it is thread safe, and a package cannot guess",
            root.display()
        ));
    }
    // The engine to ship beside the module. On Windows a shared build has `php8ts.dll`/`php8.dll`; on
    // Unix the shared engine is the SDK's embed library (`libphp.so`). Distro packages may instead
    // name a system library to symlink (`--engine-link`) so the plugin does not duplicate PHP's own
    // shared object.
    let engine = sdk.engine_dll.as_deref().unwrap_or(&sdk.embed_lib);
    if sdk.engine_dll.is_some() && !engine.is_file() {
        return Err(format!("{} has no engine binary to ship", root.display()));
    }

    std::fs::create_dir_all(&out).map_err(|err| format!("{}: {err}", out.display()))?;

    // 2. The module, then the engine beside it — which is the layout the module's rpath promises.
    let mut shipped = Vec::new();
    let module = module_override.unwrap_or_else(default_module_path);
    if !module.is_file() {
        return Err(format!(
            "{} is missing; build -p volucer-php-module --release first",
            module.display()
        ));
    }
    // The package ships the module under the name the documentation and the Volucer configuration
    // examples use — `volucer_php.so` on Unix, `volucer_php.dll` on Windows. Cargo prefixes a Linux
    // cdylib with `lib`, and `libvolucer_php.so` is what the build directory holds; the manifest
    // names the file that was actually copied, so both spellings work, but the documented one is
    // what an operator types in a `module =` line.
    let built_module = module
        .file_name()
        .ok_or_else(|| format!("{} has no file name", module.display()))?;
    let module_name = if cfg!(windows) {
        built_module.to_string_lossy().into_owned()
    } else if cfg!(target_os = "macos") {
        "volucer_php.dylib".to_string()
    } else {
        "volucer_php.so".to_string()
    };
    copy(&module, &out.join(&module_name))?;
    shipped.push(module_name.clone());

    if let Some(target) = engine_link {
        let link = out.join(engine_file_name(engine));
        if link.exists() {
            std::fs::remove_file(&link).ok();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link)
            .map_err(|err| format!("symlink {} -> {target}: {err}", link.display()))?;
        #[cfg(windows)]
        std::fs::copy(&target, &link)
            .map_err(|err| format!("copy {} -> {}: {err}", target, link.display()))?;
        shipped.push(
            link.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
    } else {
        // A distro's shared engine is often named `libphp8.5.so` while the module links `libphp.so`
        // and the loader looks for `libphp.so` via `$ORIGIN`; shipping it under the name the module
        // links is what lets `verify` and `dlopen` find it. On macOS the name is `libphp.dylib`
        // -- the module links `@rpath/libphp.dylib`, and shipping `libphp.so` there produced a
        // package whose module could not load on any machine.
        let engine_name = engine_file_name(engine);
        copy(engine, &out.join(&engine_name))?;
        shipped.push(engine_name);

        // 3. The engine's closure. `deplister` is the tree's own answer to "what does this need", so it
        //    is used when present; otherwise the sibling DLLs, which is the layout a PHP tree has.
        for dependency in engine_dependencies(engine, &sdk) {
            let Some(name) = dependency.file_name() else {
                continue;
            };
            let name = name.to_string_lossy().into_owned();
            if shipped.contains(&name) {
                continue;
            }
            copy(&dependency, &out.join(&name))?;
            shipped.push(name);
        }
    }

    // **OPcache, when the PHP build makes it a shared extension (8.3 and 8.4).** `build-php-sdk.sh`
    // copies it beside the engine and the runtime zip on Windows carries it under `ext/`; the
    // shim finds it through the engine's own directory and loads it with `zend_extension=`, which
    // is what makes `opcache_get_status()` exist at all on those versions. Leaving it out of the
    // package is a package that works on the build machine (the SDK has the file) and has no
    // accelerator anywhere else. PHP 8.5 has it builtin and there is nothing to copy.
    if let Some(opcache) = opcache_extension(&sdk) {
        let name = opcache
            .file_name()
            .ok_or_else(|| format!("{} has no file name", opcache.display()))?
            .to_string_lossy()
            .into_owned();
        copy(&opcache, &out.join(&name))?;
        shipped.push(name);
    }

    let mut host_name = None;
    if let Some(host) = host_override {
        if !host.is_file() {
            return Err(format!("{} is missing", host.display()));
        }
        let name = host
            .file_name()
            .ok_or_else(|| format!("{} has no file name", host.display()))?
            .to_string_lossy()
            .into_owned();
        copy(&host, &out.join(&name))?;
        shipped.push(name.clone());
        host_name = Some(name);
    }

    // 4. The manifest, from the SDK rather than from constants.
    let zend_api = sdk.module_api.ok_or_else(|| {
        format!(
            "{} declares no ZEND_MODULE_API_NO, so a package built from it cannot say which \
             extensions are compatible with it",
            sdk.include_dir.display()
        )
    })?;
    let target = target_triple();
    // **The thread model is a fact about the artifact, so it is emitted rather than assumed.** A
    // module is only legal on a ZTS engine, and saying so in the package is what lets an operator (and
    // `verify`) compare the claim against the binary instead of trusting the directory's name.
    let threading = sdk_threading;
    let mut capabilities = Vec::new();
    capabilities.extend(["embedded", "worker", "per_request"]);
    if host_name.is_some() {
        capabilities.push("isolated_host");
    }
    let capabilities = capabilities
        .iter()
        .map(|cap| format!("\"{cap}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut optional = String::new();
    if let Some(host) = &host_name {
        optional.push_str(&format!("host = \"{host}\"\n"));
    }
    if let Some(config) = &config_file {
        optional.push_str(&format!("config_file = \"{config}\"\n"));
    }
    if let Some(dir) = &extension_dir {
        optional.push_str(&format!("extension_dir = \"{dir}\"\n"));
    }
    let manifest = format!(
        r#"# Written by `cargo run -p volucer-php-module --example package`.
# Nothing here is hand-written: the version and the module API come from the headers the module was
# built against, and `module` names the artifact that was built. Edit the generator, not this file.

abi = "1.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "{runtime}"
target = "{target}"
threading = "{threading}"

module = "{module}"
{optional}php_api = {zend_api}
zend_module_api = {zend_api}

capabilities = [{capabilities}]
"#,
        runtime = sdk.header_version,
        module = module_name.as_str(),
    );
    let manifest_path = out.join("plugin.toml");
    std::fs::write(&manifest_path, manifest)
        .map_err(|err| format!("{}: {err}", manifest_path.display()))?;

    println!("packaged {}:", out.display());
    println!("  module      {module_name}");
    println!("  threading   {threading}");
    println!("  runtime     {}", sdk.header_version);
    println!("  module API  {zend_api}");
    println!("  target      {target}");
    println!("  files       {}", shipped.len() + 1);

    // 5. Verify what was produced. A package is only as good as the comparison between it and the
    //    binary it describes, and doing that here makes a bad package a build failure.
    let report = volucer_module::verify(&out).map_err(|err| format!("verify: {err}"))?;
    if let Some(identity) = &report.identity {
        println!(
            "  verified    {} {} (module API {})",
            identity.language, identity.version, identity.module_api
        );
    }
    if !report.is_ok() {
        for problem in &report.problems {
            eprintln!("  problem     {problem}");
        }
        return Err("the package does not describe itself; see above".to_string());
    }

    // 6. The checksum list, last, so it covers the manifest and every file written above. Written
    //    after verification because a `SUMS` file over a package that is already wrong is worse than
    //    none: it makes the wrong state look vouched for.
    let sums = volucer_module::install::write_sums(&out)
        .map_err(|err| format!("writing the checksum list: {err}"))?;
    let listed = std::fs::read_to_string(&sums)
        .map(|text| text.lines().count())
        .unwrap_or(0);
    println!(
        "  checksums   {} ({listed} file{})",
        sums.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        if listed == 1 { "" } else { "s" }
    );
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::copy(from, to)
        .map(|_| ())
        .map_err(|err| format!("copy {} -> {}: {err}", from.display(), to.display()))
}

/// The file name the shared engine is shipped under, which is the name the module links.
///
/// A distro's engine may be `libphp8.5.so` or `libphp.dylib`; the module's rpath and NEEDED name
/// are `libphp.so` on ELF and `libphp.dylib` on Mach-O (`package.rs` previously hardcoded `.so`
/// for both, and a macOS package whose module links `@rpath/libphp.dylib` could not load). On
/// Windows the engine's own name carries the threading model (`php8ts.dll` or `php8.dll`), so it
/// is kept rather than replaced.
fn engine_file_name(engine: &Path) -> String {
    if cfg!(windows) {
        engine
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "php8ts.dll".to_string())
    } else if cfg!(target_os = "macos") {
        "libphp.dylib".to_string()
    } else {
        "libphp.so".to_string()
    }
}

/// The shared OPcache extension for a PHP build that makes it one (8.3 and 8.4), when present.
///
/// 8.3 and 8.4 build OPcache as a shared extension unconditionally; 8.5 makes it builtin and ships
/// no `opcache.so`/`php_opcache.dll`. The lookup matches where `build-php-sdk.sh` and the Windows
/// runtime zip put it: beside the engine on Unix, under `ext/` on Windows.
fn opcache_extension(sdk: &Sdk) -> Option<PathBuf> {
    if cfg!(windows) {
        let ext = sdk.root.join("ext").join("php_opcache.dll");
        return ext.is_file().then_some(ext);
    }
    let so = sdk.lib_dir.join("opcache.so");
    so.is_file().then_some(so)
}

/// The module this workspace builds, in a release profile.
fn default_module_path() -> PathBuf {
    let name = if cfg!(windows) {
        "volucer_php.dll"
    } else if cfg!(target_os = "macos") {
        "libvolucer_php.dylib"
    } else {
        "libvolucer_php.so"
    };
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/release")
        .join(name)
}

/// The engine's own dependencies, as files that exist on this machine.
///
/// `deplister` is the PHP tree's tool for this and is used when it is there. Without it, every DLL
/// beside the engine is copied: a PHP tree keeps its runtime dependencies next to the engine, which
/// is why a tree is portable as a directory and why `windows.php.net`'s zip needs no installer.
fn engine_dependencies(engine: &Path, _sdk: &Sdk) -> Vec<PathBuf> {
    let Some(dir) = engine.parent() else {
        return Vec::new();
    };
    if let Some(listed) = deplister(engine, dir) {
        return listed;
    }
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
                })
                .filter(|path| path != engine)
                .collect()
        })
        .unwrap_or_default()
}

/// Ask the tree's own `deplister` what `engine` needs, keeping the ones that resolve locally.
fn deplister(engine: &Path, dir: &Path) -> Option<Vec<PathBuf>> {
    let tool = dir.join("deplister.exe");
    if !tool.is_file() {
        return None;
    }
    let output = std::process::Command::new(&tool)
        .arg(engine)
        .output()
        .ok()?;
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((name, status)) = line.rsplit_once(',') else {
            continue;
        };
        // Only the ones the tree supplies beside the engine. A system DLL is the operating system's,
        // and copying it would ship a redistributable this package has no right to.
        if status != "OK" {
            continue;
        }
        let candidate = dir.join(name.trim());
        if candidate.is_file() {
            found.push(candidate);
        }
    }
    Some(found)
}

/// The triple this build was made for.
///
/// Spelled from the compiler's own target rather than guessed from the OS, because a package that
/// said `windows` would be installed on an ARM machine by a script that could only compare strings.
fn target_triple() -> String {
    // `env!("TARGET")` is not available to a `cdylib`'s example; the build script's own target is
    // the same machine, so `cfg!` plus the architecture is enough for a package built here.
    //
    // The Linux arm is spelled with the environment rather than `env::consts::OS`: that is `"linux"`
    // on either libc, and `format!("{arch}-unknown-linux-{os}")` produced the invalid triple
    // `x86_64-unknown-linux-linux` in every Linux package. The GNU triple is what a distro build
    // (and the SDK `build-php-sdk.sh` produces) actually is.
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    match os {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "macos" => format!("{arch}-apple-darwin"),
        _ if cfg!(target_env = "musl") => format!("{arch}-unknown-linux-musl"),
        _ => format!("{arch}-unknown-linux-gnu"),
    }
}
