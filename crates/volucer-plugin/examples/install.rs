//! Write or verify a package's checksum list, or install the package.
//!
//! ```text
//! cargo run -p volucer-plugin --example install -- sums     out/php-8.5.13
//! cargo run -p volucer-plugin --example install -- verify   out/php-8.5.13
//! cargo run -p volucer-plugin --example install -- install  out/php-8.5.13 /opt/volucer/plugins
//! ```
//!
//! # Why a CLI rather than "the host does it"
//!
//! A release step already has to run somewhere with no interpreter handy — that is the whole point of
//! packaging — so the three verbs live here, where they need nothing but the filesystem. The host calls
//! [`volucer_plugin::install::install`] directly and never shells out.
//!
//! # Exit codes
//!
//! `0` success, `1` the operation was refused (with the reason on stderr), `2` the arguments were
//! wrong. A refusal is not a crash: a script that checks `$?` should see the difference.

use std::path::PathBuf;

use volucer_plugin::install;

fn main() {
    if let Err(err) = run() {
        eprintln!("install: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let verb = args
        .next()
        .and_then(|verb| verb.into_string().ok())
        .ok_or_else(usage)?;

    match verb.as_str() {
        "sums" => {
            let dir = next_path(&mut args)?;
            let path = install::write_sums(&dir).map_err(|err| err.to_string())?;
            let files = std::fs::read_to_string(&path)
                .map(|text| text.lines().count())
                .unwrap_or(0);
            println!("wrote {} ({files} files)", path.display());
            Ok(())
        }
        "verify" => {
            let dir = next_path(&mut args)?;
            let files = install::verify_sums(&dir).map_err(|err| err.to_string())?;
            println!("verified {files} files in {}", dir.display());
            Ok(())
        }
        "install" => {
            let source = next_path(&mut args)?;
            let root = next_path(&mut args)?;
            let installed = install::install(&source, &root).map_err(|err| err.to_string())?;
            println!(
                "installed {} files to {}",
                installed.files,
                installed.path.display()
            );
            Ok(())
        }
        other => {
            eprintln!("unknown verb {other:?}");
            Err(usage().to_string())
        }
    }
}

fn usage() -> &'static str {
    "usage:\n  install sums    <package-dir>\n  install verify  <package-dir>\n  \
     install install <package-dir> <root-dir>"
}

fn next_path(args: &mut impl Iterator<Item = std::ffi::OsString>) -> Result<PathBuf, String> {
    args.next().map(PathBuf::from).ok_or_else(|| {
        eprintln!("{}", usage());
        "missing path argument".to_string()
    })
}
