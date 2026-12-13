//! Load a shared PHP extension into a statically linked host.
//!
//! This is the check that a static engine can still use run-time extensions, which needs the host
//! to export its symbols (`-rdynamic`, emitted by build.rs on Unix). Without that, loading any
//! extension aborts the process with `symbol lookup error: undefined symbol: _emalloc_80`, because a
//! statically linked executable otherwise exports nothing to the dynamic symbol table.
//!
//! Point `VOLUCER_TEST_EXTENSION_DIR` at a directory containing a compiled extension; the small
//! `dltest` fixture used by the crate's own probes will do.
//!
//! # An extension that is not there is a result, not a failure
//!
//! This reports `loaded=0` when the extension is absent, and that is the documented shape: on a
//! machine with no extension to test there is nothing to say beyond "no". It became a panic when
//! `Engine::start` started refusing a declared extension that did not load, which is correct for a
//! *host* and wrong for *this* — the whole point here is to report whether an extension loads.
//!
//! So the refusal is what gets printed, rather than propagated: the names PHP did not find and, when
//! there is one, PHP's own explanation. When the explanation is empty this says so instead of
//! pretending the engine was healthy, because an empty explanation is itself worth seeing.
//!
//! Note the ordering: `extension_dir` and `extension` are `PHP_INI_SYSTEM` directives, so they can
//! only be set before the engine starts. `Engine::set_ini` refuses them at run time, by design.

use std::path::PathBuf;

use volucer_php_ffi::{Engine, Error, Request};

fn main() {
    if !volucer_php_ffi::LINKED {
        println!("no PHP engine linked; rebuild with PHP_SDK_PATH set");
        return;
    }
    let dir = std::env::var_os("VOLUCER_TEST_EXTENSION_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("volucer-php-extensions"));
    let module = std::env::var("VOLUCER_TEST_EXTENSION").unwrap_or_else(|_| "dltest".to_string());
    println!("extension dir: {}", dir.display());
    println!("extension:     {module}");

    // This directory holds the probe script below, and on a fresh machine it does not exist. It was
    // previously only ever present because a caller had populated it with the extension under test,
    // so writing into it failed with `NotFound` — a panic that reads as a missing engine rather than
    // a missing directory. Whether an extension is actually there is reported by `loaded=` instead.
    std::fs::create_dir_all(&dir).expect("create the extension directory");

    // Before start: these are PHP_INI_SYSTEM, so a run-time set would be refused.
    Engine::set_ini_entries(&format!(
        "extension_dir={}\nextension={module}\n",
        dir.display()
    ))
    .expect("ini entries accepted");

    let engine = match Engine::start() {
        Ok(engine) => engine,
        Err(Error::ExtensionNotLoaded { missing, log }) => {
            // Reported rather than propagated: this example exists to say whether an extension
            // loads, so "this one did not" is its answer. The names come from the engine's registry
            // check and the log is PHP's own sentence -- including when that sentence is empty,
            // which is a fact about the run rather than something to paper over.
            println!("missing:  {}", missing.join(", "));
            println!(
                "log:      {}",
                if log.trim().is_empty() {
                    "(empty: PHP recorded no explanation for this failure)"
                } else {
                    log.trim()
                }
            );
            println!("loaded=0");
            return;
        }
        Err(err) => panic!("engine starts: {err}"),
    };
    let thread = engine.attach().expect("attach");

    let script = dir.join("probe.php");
    std::fs::write(
        &script,
        r#"<?php
echo 'sapi=', PHP_SAPI, "\n";
echo 'zts=', (int) ZEND_THREAD_SAFE, "\n";
echo 'extension_dir=', ini_get('extension_dir'), "\n";
$module = getenv('VOLUCER_TEST_EXTENSION') ?: 'dltest';
echo 'loaded=', (int) extension_loaded($module), "\n";
if (function_exists('dltest_hello')) { echo dltest_hello(), "\n"; }
"#,
    )
    .expect("write probe script");

    let request = Request {
        method: "GET",
        uri: "/probe.php",
        query_string: "",
        content_type: None,
        cookie: None,
        body: b"",
        server: vec![],
        timeout: Some(5),
    };
    let response = thread.execute(&script, &request).expect("run");
    print!("{}", String::from_utf8_lossy(&response.body));
    if !response.log.is_empty() {
        println!("php log:\n{}", response.log);
    }
    drop(thread);
    engine.stop();
}
