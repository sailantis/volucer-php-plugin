//! `volucer-php-host`: serve PHP over the language protocol, in a process of its own.
//!
//! ```text
//! volucer-php-host --listen 127.0.0.1:9042 --ini "extension_dir=/opt/php/ext" --script /srv/app/index.php
//! ```
//!
//! # Why the fallback exists
//!
//! The direct module is faster — a request is a function call because PHP shares the host's address
//! space — and that same property means a fault in a native extension takes the whole server down.
//! This process is the other side of that trade: PHP still runs the same engine, through the same
//! SAPI shim, but a crash costs one worker. The measured cost is one process hop.
//!
//! # What a supervisor needs
//!
//! - **A readiness signal.** `ready` is printed on stdout *after* the port is bound and the engine
//!   has started, so a script waits for the line rather than sleeping. Printing it earlier would
//!   announce a worker that cannot serve.
//! - **A clean drain.** The client can send `Drain` or `Recycle`, and the connection then ends after
//!   the request in flight. Closing the socket does the same, which is what makes a polite stop
//!   graceful for a worker that has finished its request.
//! - **Restartability.** Nothing is written outside the PHP process, so a supervisor may start a
//!   replacement immediately. The one exception is PHP's own session files, which live where the
//!   application's ini says.

use std::path::PathBuf;

use volucer_php_ffi::host::{self, Config};

fn main() {
    if let Err(err) = run() {
        eprintln!("volucer-php-host: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut listen = None;
    let mut config = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" | "-l" => {
                listen = Some(args.next().ok_or("--listen needs an address")?);
            }
            "--ini" | "-i" => {
                let value = args.next().ok_or("--ini needs a value")?;
                // A repeated `--ini` appends, so a supervisor can compose lines without quoting a
                // whole multi-line string.
                if !config.ini.is_empty() {
                    config.ini.push('\n');
                }
                config.ini.push_str(&value);
            }
            "--script" | "-s" => {
                config.script = Some(PathBuf::from(args.next().ok_or("--script needs a path")?));
            }
            "--timeout" | "-t" => {
                let value = args.next().ok_or("--timeout needs seconds")?;
                // `0` means PHP's own `max_execution_time`, which is a real setting rather than a
                // disabled feature, so it maps to `None` rather than to `Some(0)`.
                let seconds: u64 = value
                    .parse()
                    .map_err(|_| format!("--timeout {value:?} is not a number of seconds"))?;
                config.timeout = (seconds > 0).then_some(seconds);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--version" | "-V" => {
                println!(
                    "volucer-php-host {} (php {})",
                    env!("CARGO_PKG_VERSION"),
                    engine_version()
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}\n\n{USAGE}")),
        }
    }

    let listen = listen.ok_or_else(|| format!("no --listen address\n\n{USAGE}"))?;

    if !config.ini.is_empty() {
        volucer_php_ffi::Engine::set_ini_entries(&config.ini)
            .map_err(|err| format!("the ini was refused: {err}"))?;
    }

    // A declared extension that did not load is refused inside `listen`, at startup, which is the
    // only moment the operator can still fix it. The message says which one and why.
    host::listen(&listen, &config).map_err(|err| err.to_string())
}

fn engine_version() -> String {
    if volucer_php_ffi::LINKED {
        volucer_php_ffi::Engine::version()
    } else {
        "none (built without PHP_SDK_PATH)".to_string()
    }
}

const USAGE: &str = "\
usage: volucer-php-host --listen ADDRESS [options]

  -l, --listen ADDRESS   where to accept connections, e.g. 127.0.0.1:9042 (required)
  -i, --ini LINE         a php.ini line; repeatable. PHP_INI_SYSTEM directives such as
                         extension_dir only take effect here, before the engine starts
  -s, --script PATH      the script to run when a request names none
  -t, --timeout SECONDS  per-request wall clock; 0 leaves PHP's own max_execution_time
  -V, --version          print the versions and exit
  -h, --help             print this

The process prints `ready` on stdout once the port is bound and the engine is running.";
