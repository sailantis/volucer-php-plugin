//! The refusals a forking host must never get wrong, tested where they can always run.
//!
//! # Why these are not in `tests/serve.rs`
//!
//! They are about decisions that must be correct on **every** platform, including the ones where the
//! fork mode does not exist. A guard asserted only inside `#[cfg(unix)]` is a guard nobody checks on
//! Windows, and a refusal with an untested condition is the shape that stops guarding after a
//! refactor.
//!
//! Neither test needs PHP, an SDK, or a fork: both are pure predicates, which is the point of
//! factoring them out of the code that uses them.

/// A thread-safe engine must be refused by the fork mode, and the message must say what to do.
///
/// The consequence of getting this wrong is a hang or corrupted globals, not a slow request, so the
/// test asserts the *reason* rather than only the failure: an operator reading it needs to know that
/// `--disable-zts` or a different host is the answer.
#[test]
fn a_forking_host_refuses_a_thread_safe_engine_and_says_why() {
    let err = volucer_php_ffi::fork_requires_nts(true)
        .expect_err("a forked ZTS child inherits TSRM's thread table, so this must be refused");

    assert!(
        err.contains("--disable-zts"),
        "the message must name the build flag that fixes it: {err}"
    );
    assert!(
        err.contains("thread table") || err.contains("TSRM"),
        "the message must name the mechanism, not just the verdict: {err}"
    );
    assert!(
        err.contains("language-protocol") || err.contains("ZTS engine"),
        "the message must offer the alternative that suits a ZTS engine: {err}"
    );
}

/// And a non-thread-safe engine must be accepted, or the mode could never run.
///
/// The other direction of the same predicate. Worth asserting separately: a guard that refuses
/// everything passes the test above perfectly.
#[test]
fn a_forking_host_accepts_a_non_thread_safe_engine() {
    volucer_php_ffi::fork_requires_nts(false).expect("an NTS engine is exactly what fork needs");
}

/// `--serve` on a build that has no fork mode must say which part is missing.
///
/// This is the platform-dependent half of the refusal, and it has two causes that an operator can act
/// on differently: a non-Unix target, and a Unix target built without the feature. Asserting that the
/// message distinguishes them is what keeps it from degrading into "not available", which sends a
/// reader to the wrong place.
#[test]
fn an_unavailable_serve_mode_names_the_missing_part() {
    let reason = volucer_php_ffi::serve_unavailable_reason_for_test();
    match reason {
        // This build has the mode, so there is nothing to name.
        None => {
            let have_it = cfg!(all(unix, feature = "serve"));
            assert!(
                have_it,
                "a None answer means the mode is compiled in, so the cfg must agree"
            );
        }
        Some(text) => {
            assert!(
                text.contains("Unix") || text.contains("serve` feature"),
                "the message must name what is missing: {text}"
            );
            assert!(
                text.contains("--listen"),
                "the message must offer the mode that does work: {text}"
            );
        }
    }
}
