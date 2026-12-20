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
    let out = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| "usage: package <out-dir> [--module <path>]".to_string())?;
    let mut module_override = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--module") => {
                module_override = args.next().map(PathBuf::from);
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
    if sdk.thread_safety != ThreadSafety::Zts {
        return Err(format!(
            "{} is not thread safe, and a module backend serves concurrent requests",
            root.display()
        ));
    }
    let engine = sdk
        .engine_dll
        .as_deref()
        .ok_or_else(|| format!("{} has no engine binary to ship", root.display()))?;

    std::fs::create_dir_all(&out).map_err(|err| format!("{}: {err}", out.display()))?;

    // 2. The module, then the engine beside it — which is the layout the module's rpath promises.
    let module = module_override.unwrap_or_else(default_module_path);
    if !module.is_file() {
        return Err(format!(
            "{} is missing; build -p volucer-php-module --release first",
            module.display()
        ));
    }
    let module_name = module
        .file_name()
        .ok_or_else(|| format!("{} has no file name", module.display()))?;
    copy(&module, &out.join(module_name))?;
    let engine_name = engine
        .file_name()
        .ok_or_else(|| format!("{} has no file name", engine.display()))?;
    copy(engine, &out.join(engine_name))?;

    // 3. The engine's closure. `deplister` is the tree's own answer to "what does this need", so it
    //    is used when present; otherwise the sibling DLLs, which is the layout a PHP tree has.
    let mut shipped = vec![engine_name.to_string_lossy().into_owned()];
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
    let threading = sdk.thread_safety.as_str();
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
php_api = {zend_api}
zend_module_api = {zend_api}

capabilities = ["embedded", "worker", "per_request"]
"#,
        runtime = sdk.header_version,
        module = module_name.to_string_lossy(),
    );
    let manifest_path = out.join("plugin.toml");
    std::fs::write(&manifest_path, manifest)
        .map_err(|err| format!("{}: {err}", manifest_path.display()))?;

    println!("packaged {}:", out.display());
    println!("  module      {}", module_name.to_string_lossy());
    println!("  engine      {}", engine_name.to_string_lossy());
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
    let sums = volucer_plugin::install::write_sums(&out)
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
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    match os {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "macos" => format!("{arch}-apple-darwin"),
        other => format!("{arch}-unknown-linux-{other}"),
    }
}
