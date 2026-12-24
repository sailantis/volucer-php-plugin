# Loadable module and package contract

The module ABI and package manifest are the boundary between this PHP runtime and the Volucer host.

## `volucer-language-protocol`

The wire format, and **both** ends of it. The client half (`LanguageChannel`) is what Volucer's
backend will use; the runtime half (`RuntimeChannel`) is what the host executable uses. They share
one header, one flag set and one message set, so a field added on one side and not the other fails to
build rather than desynchronising a connection.

- 16-byte little-endian frame header, `crc32c` payload checksum, negotiated per connection.
- A JSON head and raw-byte body: the head is read once per request and can gain an optional field
  without a protocol bump; the body never crosses a JSON encoder.
- `body_len` is authoritative *and* the last body frame carries `LAST`. `None` means streamed, which
  is a distinct claim from `Some(0)` — a zero-length body is a real answer.
- Telemetry (`Log`, `Metric`) is legal between any two frames and is skipped or collected rather
  than failing the request.

## `volucer-plugin`

A thin re-export of the manifest and discovery types, which live in `volucer-module` in the Volucer
repository. It exists so this repository names one dependency rather than duplicating a type the host
already enforces; see [Repository boundary](#repository-boundary) for why that moved. The package
checksum and install library moved to `volucer-module::install` as well, and the commands are part of
Volucer's binary as `volucer plugin`; this repository keeps only package assembly.

`plugin.toml` still describes: ABI, language, exact runtime version, PHP/Zend module APIs, target
triple, artifacts (`module` and/or `host`), extension directory, and capabilities.

- A **major** ABI mismatch is refused; a newer minor is accepted, because additions are additive.
- A PHP package must declare `php_api` and `zend_module_api`. A version string alone is not enough:
  two 8.5 builds with different module APIs cannot share extensions.
- **An artifact follows from a capability, in both directions.** A package that claims `embedded` must
  name a `module`; one that claims `isolated_host` must name a `host`; and a declared artifact with no
  capability that would select it is refused, because it is always a mistake.
- Manifest paths must stay inside the package — a package cannot name `../host` as its executable.
- Package discovery is explicit: its API accepts `VOLUCER_PLUGIN_PATH` or a caller-supplied
  directory. Embedded backends do not use that search path; their main configuration names the
  module file directly. There is no implicit search of the executable's own directory.
- A directory that exists but has an invalid manifest is an error, not a silent skip: a plugin the
  operator believes is installed must not disappear.

## `volucer-php-module`

Loadable PHP: one engine per host process, behind a versioned C ABI. This is the `mod_php` shape —
a request costs a function call, not a socket round trip.

```c
int abi = vm_abi_version();              /* refuse anything but VM_ABI_VERSION */
vm_identity id;  vm_identity(&id);       /* language, version, linked, zts, module_api */
vm_start(NULL);                           /* once, from one thread */
vm_thread_attach();                       /* per lane, before its first request */
vm_request req = { /* borrowed buffers */ };
vm_response out = {0};
if (vm_execute(&req, &out) == VM_OK) { /* out.outcome, out.status, out.body, out.headers */ }
vm_response_free(&out);
vm_thread_detach();
vm_stop();                                /* on the thread that called vm_start */
```

Four rules the ABI encodes rather than documents:

- **Error and outcome are separate.** `vm_execute` returns `VM_OK` whenever a response exists,
  including one from `exit()` or a bailout; `out.outcome` says how the script ended. Folding the two
  together reports a fatal `exit()` as a transport failure and loses PHP's error page.
- **No Rust type crosses the boundary.** Pointers, lengths, integers and module-owned buffers only. A
  `String`, `Vec`, `Result` or `&str` would make the contract depend on Rust's layout and version.
- **No panic reaches the host.** A panic across `extern "C"` is undefined behaviour, so every entry
  point that can run plugin code catches it and returns `VM_ERR_PANIC`.
- **One engine per process, and its life is the process's.** `vm_start` twice is `VM_ERR_ALREADY_STARTED`.
  The engine is held in a `ManuallyDrop` on the starting thread deliberately: a thread-local `Engine`
  would run `engine_stop()` when that thread exited and tear the engine down under every other lane.
  Measured as a batch of `SIGSEGV`s and `no PHP engine` errors before the fix.

Without `PHP_SDK_PATH` the crate still builds — into a real shared object that reports
`linked = false`, returns `VM_ERR_NO_ENGINE` from every engine call, and makes `direct_load` exit
non-zero. A stub says it is a stub.

### A loadable module cannot embed a static engine

Three probe results decided the build shape, and two of them contradict the intuition:

| Probe | Result |
|---|---|
| Rust `cdylib` + statically linked C engine | **1** exported symbol (`module_entry`); the engine's stayed hidden, on Linux and Windows |
| Add `-Wl,--export-dynamic` | No change — rustc also passes a `local: *` version script for `cdylib`, which wins |
| Second version script re-exporting `*` | Works with rust-lld, **rejected by GNU ld** (`anonymous version tag cannot be combined with other version tags`) |
| `cdylib` + **shared** engine | Exports only its own ABI; engine appears as `NEEDED` |

So `build.rs` refuses a static SDK with that explanation. This is the opposite of `volucer-php-ffi`'s
choice, and deliberately so: an *executable* exports symbols when told to, a *shared object*'s export
table is already fixed. Same engine, different container.

### What `RTLD_GLOBAL` actually buys

The header says "load with global visibility or extensions fail". True of the loader path, and
narrower than the summary:

- An extension loaded **through PHP** (`extension=`, `dl()`) resolves against the engine, because the
  engine is a `NEEDED` dependency and PHP's own `dlopen` runs inside the engine's scope. Measured
  working even under `RTLD_LOCAL`.
- An extension loaded **by the host from the main program's scope** does not. Measured with a C
  loader: `RTLD_LOCAL` → `undefined symbol: zend_wrong_parameters_count_error`; `RTLD_GLOBAL` → loads.

`RTLD_GLOBAL` is therefore the default, for the case a host can actually hit. `VOLUCER_PHP_RTLD=local`
exists so the difference can be reproduced rather than believed.

### The test harness models the host, not libtest

The ABI requires `vm_start` and `vm_stop` on the same thread, and every other thread to detach before
it exits. libtest runs each test on a fresh thread, so the suite starts the engine on a dedicated
owner thread that parks for the process's life, and attaches through a guard that detaches on drop.
Without that, the first engine test passed and every later one saw a TSRM failure — which is the same
constraint a real host has, for the same reason.

## Where the loader lives

The host-side ABI responsibilities (`dlopen` with global visibility, the ABI check, complete symbol
resolution, and the safe `RequestView`/`ResponseView` types) live in **`crates/volucer-module` in the
Volucer repository**, not here.

**The ABI version is a promise the host makes**, not an agreement between two peers: a module may only use
entry points that some Volucer release implements, so the loader's version has to be Volucer's version. A
module that pinned `volucer-module` from this repository would be pinning a number that could drift from
the server it has to run under.

This workspace consumes it by git tag, in `crates/volucer-php-module/tests/conformance.rs`, which is what
makes the conformance test a statement about one release:

```toml
[dev-dependencies]
volucer-module = { git = "https://github.com/sailantis/volucer", tag = "v0.10.0-rc.5" }
```

The split is deliberate and it is what keeps each CI self-contained: Volucer tests the loader against a
fixture module it builds itself (no PHP SDK needed on any platform), and this repository tests the real
`volucer_php` through that loader. Neither job can pass by accident on a machine that lacks the other half.

## Repository boundary

| Lives here | Lives in Volucer |
|---|---|
| the PHP/Zend C shim and its Rust wrapper | the plugin manifest contract (`Manifest`, discovery, package verification) |
| the loadable `volucer_php` module and its C ABI | the package checksum and installer library (`volucer-module::install`) |
| the PHP engine build and SDK pinning | the module loader and the ABI header |
| `volucer-php-host` | plugin discovery and capability negotiation |
| PHP conformance and benchmark suites | the language protocol |
| the PHP version matrix and **package assembly** | the `volucer plugin` CLI and the `embedded_language` backend and its supervision |
| | routing, TLS, static files, telemetry |

The manifest moved into Volucer in this change, for the reason `volucer-module` already lived there:
a manifest is a **promise the host enforces**, so the type that holds it belongs on the side that
refuses the mismatch. `crates/volucer-plugin` here now re-exports those types rather than defining
them, which is what keeps one definition and one owner. The installer is host-owned for the same reason:
the layout it installs into is the layout the host resolves, so `volucer-module::install` owns the
`SUMS` format, the `<language>-<runtime>` target directory and the atomic rename, and `volucer plugin`
exposes it as a command.

## Package layout and engine location

A package is one directory per PHP version and target. `cargo run -p volucer-php-module --example
package -- <out-dir>` assembles it and writes the manifest from the build, then verifies what it
produced — a package that does not describe itself is a build failure rather than something an
operator finds later.

```text
php-8.5.13/
  plugin.toml          written by the packaging step, never hand-written
  volucer_php.so       the module: module = "volucer_php.so"
  libphp.so            the engine, BESIDE the module — see below
  ext/                 extension_dir, if the package declares one
  php.ini              optional
```

**The engine must sit beside the module, and that is not a style choice.** The module is linked with
an rpath of `$ORIGIN` (`@loader_path` on macOS), so the loader looks for the engine in the module's own
directory and nowhere else. A package that put the engine one directory down works on the machine that
built it — where the SDK also put the engine on `PATH` — and fails on every other with a message about
a missing library rather than about a broken package.

## Installing a version, atomically

A plugin root holds one directory per version, so several PHP builds can be installed side by side and
a host selects one by version:

```text
/opt/volucer/plugins/
  php-8.4.24/
  php-8.5.13/
```

```text
volucer plugin sums    out/php-8.5.13                         # write SUMS
volucer plugin verify  out/php-8.5.13                         # check it before shipping
volucer plugin install out/php-8.5.13 /opt/volucer/plugins
```

The verbs are part of the `volucer` binary and use `volucer-module::install`; from a Volucer checkout
they also run as `cargo run -p volucer -- plugin <command> <args>`. The packaging step already writes
`SUMS`, last, so the list covers the manifest and every file it produced.

`SUMS` is `sha256`, two spaces, then the name — the format `sha256sum -c` already reads, sorted so two
releases of identical content produce identical files:

```text
7211a9f3b4b0f8c0ec575e91777125c0e5ac612ffc3dea6ca7680575bb216900  php8ts.dll
c63d4247e6e3f32097cd481956e399641d438e7ec06805bf7f3d266adf3d2667  plugin.toml
45227bd5ba5f671fe16d16972684657e5d471fe16a78a91c466d07acbc53f579  volucer_php.dll
```

The install is ordered so that no failure is visible to a host:

1. **verify the source** — a package is checked before anything is copied, because installing first and
   checking afterwards leaves a bad package where the next start finds it;
2. **refuse an occupied target** — `php-8.5.13` existing is an error, not an overwrite. Replacing a
   version is meant to be a deliberate act (remove, then install), because a silent overwrite is how
   two builds end up in one directory;
3. **copy into a sibling staging directory** on the same filesystem, so the last step is a `rename`
   rather than an interruptible recursive copy;
4. **verify the staging copy** — a short write or a full disk produces a directory that looks right and
   is not;
5. **rename** into `<language>-<runtime>` (`php-8.5.13` for a PHP package), where the version comes
   from the package's own manifest rather than from the caller.

Only step 5 makes the package visible, so a crash, `Ctrl-C` or full disk anywhere earlier leaves the
root exactly as it was, with no staging directory behind.

Two refusals are worth knowing because they look pedantic and are not:

- a file that is **present but not listed** in `SUMS` fails the install. `SUMS` is what the release
  vouches for, and an extra file is either a packaging mistake or something added afterwards.
- `SUMS` naming **itself** is refused. The first version of `write_sums` hashed its own previous
  output, so the second run produced a list that could never verify — and the file still looked
  plausible, which is why the test that caught it asserts on reproducibility rather than only on
  success.

**This is integrity, not authentication.** A digest proves the bytes match the archive; it does not
prove who produced the archive. Anyone who can replace the package can replace `SUMS` with it. Signing
needs a key and a trust decision that belongs to the deployment, and the installer says so rather than
implying a guarantee it does not provide.

## Emitting the manifest rather than writing it

Every number in it is a fact about a specific build, and each has a way of being wrong when written by
hand:

| Field | Where it comes from | What a hand-written one gets wrong |
|---|---|---|
| `runtime` | `main/php_version.h` | a package built against a different tree claims the wrong interpreter |
| `zend_module_api` | `Zend/zend_modules.h` | extensions compiled for one API load against another |
| `module` | the artifact that was built | the file name differs per platform |
| engine closure | the tree's own `deplister`, else the sibling DLLs | copying only the engine fails off the build machine |

`volucer-php-sdk`'s `Sdk::module_api` reads the header, so the packaging step cannot disagree with
the compiler that built the module.

## Verifying a package

```text
cargo run -p volucer-module --example verify-package -- /opt/volucer/plugins/php-8.5.13
```

Exit code 1 when the package is inconsistent. `volucer check` runs the same code and **fails the
check** rather than warning: every other preflight finding is a legitimate intermediate state, and a
package whose manifest disagrees with its own binary is not.

What it compares, and why each one needs the loaded module:

- the module actually opens — a module that cannot be loaded is a finding, not an absence of one [^3];
- `runtime` against what the module reports from `vm_identity`;
- `zend_module_api` against the module's own number;
- `language` against the module's own;
- the engine's presence beside the module;
- the file at `module` is a shared object rather than a text file with the right name.

[^3]: This was a real bug in the first version: a failed load returned early and reported only the
engine check, so a package whose module failed for any *other* reason came back "consistent". Caught
by verifying a package whose engine closure was incomplete.
