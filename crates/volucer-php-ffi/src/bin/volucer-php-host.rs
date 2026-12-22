//! `volucer-php-host`: serve PHP in a process of its own.
//!
//! ```text
//! volucer-php-host --listen 127.0.0.1:9042 --ini "extension_dir=/opt/php/ext" --script /srv/app/index.php
//! volucer-php-host --serve --listen unix:/run/app/workers.sock --script /srv/app/index.php
//! ```
//!
//! # Two front-ends, one engine
//!
//! `--listen` speaks the **language protocol** and serves one connection at a time, which is the
//! fallback for a ZTS engine or for a host that wants one process per connection.
//!
//! `--serve` speaks the **worker protocol** and boots the engine *once*, then `fork()`s a child per
//! accepted connection. That is what makes an NTS engine cheap: the child inherits the interpreter,
//! the loaded classes and the OPcache segment copy-on-write, so N connections cost one boot.
//! `kind = "attach"` already supervises exactly this — it spawns the command, gates on the handshake
//! and dials `workers` connections — so there is no new backend and no new supervisor.
//!
//! # Why the fallback exists at all
//!
//! The direct module is faster — a request is a function call because PHP shares the host's address
//! space — and that same property means a fault in a native extension takes the whole server down.
//! Both of these processes are the other side of that trade: PHP still runs the same engine, through
//! the same SAPI shim, but a crash costs one worker. The measured cost is one process hop.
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
    let mut serve = false;
    // Read in `--serve` mode only, to print a note about which number actually decides. A build
    // without `serve` still parses it so `--workers N` does not become an unknown argument.
    #[cfg_attr(
        not(all(unix, feature = "serve")),
        allow(unused_variables, unused_assignments)
    )]
    let mut workers_hint = None;
    let mut config = Config::default();
    // Read in `--serve` mode only. Parsed in every build so an operator who passes it does not get
    // "unknown argument" from a build that simply cannot use it. The `ServeMode` type lives behind
    // `serve`, which is Unix-only, so a build without it parses nothing and `--serve` refuses with
    // `serve_unavailable_reason()` before the mode is ever read.
    #[cfg(all(unix, feature = "serve"))]
    let mut requested_mode: Option<volucer_php_ffi::serve::ServeMode> = None;
    #[cfg(not(all(unix, feature = "serve")))]
    #[allow(unused_variables)]
    let requested_mode: Option<()> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--serve" => serve = true,
            "--serve-mode" => {
                let value = args
                    .next()
                    .ok_or("--serve-mode needs resident or per-request")?;
                #[cfg(all(unix, feature = "serve"))]
                {
                    let parsed =
                        volucer_php_ffi::serve::ServeMode::parse(&value).ok_or_else(|| {
                            format!("--serve-mode {value:?} is not `resident` or `per-request`")
                        })?;
                    requested_mode = Some(parsed);
                }
                #[cfg(not(all(unix, feature = "serve")))]
                {
                    let _ = value;
                }
            }
            "--workers" | "-w" => {
                // Accepted and *deliberately ignored*: the number of children is decided by how many
                // connections the supervisor dials, which is `attach`'s `workers` setting. Reading it
                // here would be a second copy of one number, and the two would drift. Kept as an
                // argument because it is what an operator reaches for, and refusing it would send
                // them looking for a flag that does not exist. Consumed either way so the value is
                // not mistaken for the next argument.
                let value = args.next().ok_or("--workers needs a number")?;
                workers_hint = Some(value);
                // Read only in `--serve` mode, where it prints which number actually decides. The
                // assignment above still has to happen in every build so the value is consumed
                // rather than parsed as the next argument; this keeps that from being a warning.
                let _ = &workers_hint;
            }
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

    // `--listen` is optional only in `--serve` mode, where `VOLUCER_RELAY_SOCKET` is the fallback.
    // That variable is what `attach` exports, so a configuration can say
    // `command = "volucer-php-host --serve"` with no path in it and have both sides read one value.
    let listen = match listen {
        Some(address) => address,
        // The environment variable only exists in a build that can serve. In any other build the
        // empty answer falls through to the "needs --listen" error below, which names the real
        // problem instead of an environment variable that build cannot use.
        #[cfg(all(unix, feature = "serve"))]
        None => {
            if !serve {
                return Err(format!("no --listen address\n\n{USAGE}"));
            }
            std::env::var(volucer_php_ffi::serve::RELAY_SOCKET_ENV).unwrap_or_default()
        }
        #[cfg(not(all(unix, feature = "serve")))]
        None => {
            if !serve {
                return Err(format!("no --listen address\n\n{USAGE}"));
            }
            String::new()
        }
    };
    let listen = listen.trim().to_string();
    if listen.is_empty() {
        return Err(format!("no --listen address\n\n{USAGE}"));
    }

    if !config.ini.is_empty() {
        volucer_php_ffi::Engine::set_ini_entries(&config.ini)
            .map_err(|err| format!("the ini was refused: {err}"))?;
    }

    if serve {
        #[cfg(all(unix, feature = "serve"))]
        return run_serve(&listen, &config, workers_hint.as_deref(), requested_mode);
        #[cfg(not(all(unix, feature = "serve")))]
        return Err(serve_unavailable_reason());
    }
    // A declared extension that did not load is refused inside `listen`, at startup, which is the
    // only moment the operator can still fix it. The message says which one and why.
    host::listen(&listen, &config).map_err(|err| err.to_string())
}

/// Run the fork-per-connection mode.
///
/// The readiness line is printed **after** the engine is booted and before the first accept, because a
/// supervisor's `ready_timeout_ms` is measuring the boot: printing earlier would announce a master that
/// cannot yet answer a handshake, which is the one thing the gate exists to prevent.
#[cfg(all(unix, feature = "serve"))]
fn run_serve(
    listen: &str,
    config: &Config,
    workers_hint: Option<&str>,
    requested_mode: Option<volucer_php_ffi::serve::ServeMode>,
) -> Result<(), String> {
    let serve_config = volucer_php_ffi::serve::ServeConfig {
        listen: listen.to_string(),
        ini: config.ini.clone(),
        script: config.script.clone(),
        timeout: config.timeout,
        // `max_requests` is the supervisor's `attach` setting, applied by draining the worker rather
        // than by a number here: one copy of it, in the configuration that owns it.
        max_requests: None,
        mode: requested_mode.unwrap_or_default(),
    };
    // Refused here rather than discovered on the first connection. `resident` runs its entrypoint
    // once per child inside one PHP request, so the entrypoint is a loop and has to be named; the
    // per-request mode is what a one-shot script needs. Getting the pair wrong produces a child that
    // answer nothing, which is indistinguishable from a broken application.
    if serve_config.mode == volucer_php_ffi::serve::ServeMode::Resident
        && serve_config.script.is_none()
    {
        return Err(
            "--serve-mode resident needs --script: the entrypoint is run once per child and loops \
             over requests. Pass --serve-mode per-request for a script that answers one request and \
             returns."
                .to_string(),
        );
    }
    let mode = serve_config.mode;
    let serve = volucer_php_ffi::serve::Serve::bind(serve_config)
        .map_err(|err| format!("cannot listen on {listen}: {err}"))?;

    println!("volucer-php-host listening on {}", serve.local());
    println!("php {}", engine_version());
    // Printed because the two modes have a 40% throughput difference and produce different
    // requirements on the entrypoint: a run that does not say which one it is cannot be compared with
    // another, and a `resident` child serving a one-shot script looks like an application bug.
    println!("serve mode {}", mode.as_str());
    // A hint that disagrees with `attach`'s `workers` is the operator's business, but it is worth
    // saying which number actually decides, because a mistyped `--workers` would otherwise look like
    // a supervisor that ignores it.
    if let Some(hint) = workers_hint {
        println!(
            "note: --workers {hint} is ignored; the number of children is how many connections the \
             supervisor dials (attach's `workers`)"
        );
    }
    println!("ready");
    {
        use std::io::Write as _;
        std::io::stdout().flush().map_err(|err| err.to_string())?;
    }

    serve.run().map_err(|err| err.to_string())
}

fn engine_version() -> String {
    if volucer_php_ffi::LINKED {
        volucer_php_ffi::Engine::version()
    } else {
        "none (built without PHP_SDK_PATH)".to_string()
    }
}

/// Why `--serve` cannot run in this build, as a message an operator can act on.
///
/// # Why this is a function the build always compiles
///
/// The refusal has to be *checkable*, not merely written. `--serve` is compiled out on Windows and
/// without the `serve` feature, so a version of this text inlined at the call site is exercised by
/// nothing — and the one thing it must never do is claim the mode is unavailable without saying what
/// is missing. Splitting it out means a test can assert the message on every platform, including the
/// two where the mode genuinely does not exist.
#[cfg(not(all(unix, feature = "serve")))]
fn serve_unavailable_reason() -> String {
    // One source for this answer: `serve_unavailable_reason_for_test` is what the always-compiled
    // suite asserts, so the binary and the test cannot drift into saying different things.
    let reason = volucer_php_ffi::serve_unavailable_reason_for_test()
        .unwrap_or_else(|| "--serve is not available in this build".to_string());
    format!("{reason}\n\n{USAGE}")
}

const USAGE: &str = "\
usage: volucer-php-host MODE [options]

Modes (exactly one):
  (default)              serve one connection at a time over the language protocol
  --serve                boot PHP once, then fork a child per connection and speak the worker
                         protocol. Unix only, and requires an NTS engine. This is the mode
                         `kind = \"attach\"` supervises: set
                         command = \"volucer-php-host --serve\" and workers = N

Options:
  -l, --listen ADDRESS   where to accept connections, e.g. 127.0.0.1:9042 or
                         unix:/run/app/workers.sock (required, except in --serve mode where
                         VOLUCER_RELAY_SOCKET supplies it)
  -i, --ini LINE         a php.ini line; repeatable. PHP_INI_SYSTEM directives such as
                         extension_dir only take effect here, before the engine starts
  -s, --script PATH      the script to run when a request names none
  -t, --timeout SECONDS  per-request wall clock; 0 leaves PHP's own max_execution_time
  -w, --workers N        accepted and ignored in --serve mode; the number of children is how
                         many connections the supervisor dials
  -V, --version          print the versions and exit
  -h, --help             print this

The process prints `ready` on stdout once the port is bound and the engine is running.";
