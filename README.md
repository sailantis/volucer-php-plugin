# volucer-php-plugin

The PHP runtime plugin for [Volucer](https://github.com/sailantis/volucer). It embeds one PHP engine per runtime process and serves requests either through a loadable module or an isolated host process.

## How it fits

Volucer owns the HTTP listener, routing, TLS, static files, and process supervision. This repository supplies the PHP runtime:

```text
Volucer
├── embedded_language ── volucer_php module (same process; ZTS)
├── embedded_prefork ─── NTS module; manager forks PHP workers (Unix)
├── isolated_host ────── volucer-php-host --listen (language protocol)
└── attach ───────────── volucer-php-host --serve (Unix; worker protocol; NTS)
```

A process hosts one PHP engine. To run different PHP versions, install separate plugin packages and configure separate runtime processes. `embedded_language` needs a ZTS module because it serves concurrent lanes in one process. Unix-only `embedded_prefork` instead requires an NTS module: a manager starts PHP and forks workers, each serving requests through its inherited interpreter. The isolated host can use either ZTS or NTS; NTS can use distribution-provided extensions built for that engine.

## Runtime artifacts

| Artifact | Volucer mode | Engine model | Description |
|---|---|---|---|
| `volucer_php.so` / `.dylib` / `.dll` | `embedded_language` | ZTS | Loadable module; runs PHP in Volucer's process without a socket hop. Supports `per_request` and `worker` modes. |
| `volucer_php.so` / `.dylib` | `embedded_prefork` | NTS, Unix | NTS module; a manager starts PHP once and forks request-serving workers. Supports `per_request` and `worker` modes. |
| `volucer-php-host --listen` | `isolated_host` | ZTS or NTS | One isolated host process per worker; communicates over the language protocol. Build with `--features host`. |
| `volucer-php-host --serve` | `attach` | NTS, Unix | Boots PHP once, then forks a child per connection over the worker protocol. Build with `--features host,serve`. Volucer's `attach` measurement reported 89% lower resident memory for 16 workers; no throughput gain is claimed. |

## Status

| Component | Status |
|---|---|
| Language protocol, SDK validation, FFI shim, and loadable module | Implemented |
| `volucer-php-host --listen` and package assembly | Implemented |
| `volucer-php-host --serve` | Implemented; memory reduction measured |
| Manifest, loader, and package verification | Implemented in the Volucer repository |
| Multiple embedded PHP engines via `dlmopen` | Experimentally tested; not a supported baseline |

The loader, manifest contract, and package verification live in [Volucer](https://github.com/sailantis/volucer), not in this repository. This repository owns the PHP engine shim, module, host, SDK tooling, and PHP-specific tests.

## Install a release

Release archives contain a versioned package directory with `plugin.toml`, the module or host, the PHP engine and required extensions, and checksums. The release workflow verifies the archives and package manifests before publishing. See [the release process](docs/maintainers/releasing.md).

Verify and install a package with the `volucer plugin` commands:

```sh
volucer plugin verify <package-dir>
volucer plugin install <package-dir> /opt/volucer/plugins
```

`volucer plugin sums <package-dir>` writes the package's `SUMS` file, which the packaging step runs last. The commands are part of the `volucer` binary and use the library in `volucer-module` in [Volucer](https://github.com/sailantis/volucer).

Installed directories are named from the manifest runtime (for example, `php-8.5.14`) so multiple versions can coexist. For `embedded_language` and `embedded_prefork`, set `module` directly in the main config; it is an absolute path or a path relative to that config file, not a search:

```toml
[backends.app]
kind = "embedded_language"
module = "/opt/volucer/plugins/php-8.5.14/volucer_php.so"
config_file = "php-embedded.ini" # relative to the config file's directory
```

`config_file` holds the module configuration text — for PHP, `php.ini`-style `key=value` lines applied before the engine starts, the only moment `extension_dir` and `opcache.*` can be set. The same text can be written inline as `config`. The module validates the syntax at start.

`embedded_prefork` must point to an NTS-built module.

## Build from source

A Rust toolchain and PHP embed SDK are required to link an engine. The SDK is not vendored. The SDK inspector validates headers, engine version, module API, and thread model before a build; see [SDK layouts and build details](docs/design/sdk-and-builds.md).

Build an SDK from a PHP source release on Unix:

```sh
scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13 shared zts
export PHP_SDK_PATH="$HOME/php-sdk-8.5.13"
```

On Windows, merge the matching runtime and development-pack archives:

```powershell
./scripts/build-php-sdk.ps1 -Dest C:\php-sdk\8.5.13
```

A C/C++ toolchain is needed for the shim and PHP dependencies. Linux x86-64 builds also need NASM; Windows builds need a compatible MSVC toolset. See the SDK guide for platform-specific prerequisites and linkage details.

Build and test the workspace without PHP, or build a PHP-backed artifact by setting `PHP_SDK_PATH`:

```sh
cargo test --workspace
PHP_SDK_PATH=~/php-sdk-8.5.13 cargo build -p volucer-php-module
PHP_SDK_PATH=~/php-sdk-8.5.13-nts cargo build -p volucer-php-module
PHP_SDK_PATH=~/php-sdk-8.5.13 cargo build -p volucer-php-ffi --features host --bin volucer-php-host
PHP_SDK_PATH=~/php-sdk-8.5.13 cargo build -p volucer-php-ffi --features host,serve --bin volucer-php-host
PHP_SDK_PATH=~/php-sdk-8.5.13 cargo run -p volucer-php-module --example package -- out/php-8.5.13
```

Without `PHP_SDK_PATH`, the workspace builds in stub mode. Engine calls report that no PHP engine is linked; an invalid SDK path is a build error, not a silent fallback.

## Package and engine configuration

`plugin.toml` declares the plugin ABI, language, PHP runtime version, PHP and Zend module APIs, target triple, available artifacts, extension directory, optional `config_file`, and capabilities. The package verifier checks the manifest against the actual files and module identity.

The SAPI seeds `log_errors=1`, `display_startup_errors=0`, and `html_errors=0` before host-provided configuration entries. These are defaults and may be overridden. PHP startup diagnostics are available through the lifecycle log; a declared extension that fails to load causes engine startup to fail. See [diagnostics and recovery](docs/design/diagnostics-and-recovery.md).

| Variable | Purpose |
|---|---|
| `PHP_SDK_PATH` | Selects the PHP SDK at build time. |
| `VOLUCER_PLUGIN_PATH` | Search path accepted by the package-discovery API; does not configure a backend's explicit `module` path. |
| `VOLUCER_RELAY_SOCKET` | Relay address exported by Volucer's `attach` supervisor and read by `--serve` when no explicit listener is supplied. |
| `VOLUCER_PHP_RTLD=local` | Test-only switch for reproducing module loading with local symbol visibility; global visibility is the default. |
| `VOLUCER_REQUIRE_PHP=1` | Makes engine-backed test skips fail, for jobs that must exercise a real engine. |
| `VOLUCER_NO_BUILD=1` | Prevents the test harness from building a missing module artifact automatically. |

## C ABI

The loadable module exports a versioned C ABI defined in [`volucer_php_module.h`](crates/volucer-php-module/shim/volucer_php_module.h). It exposes ABI and engine identity, engine start/stop, per-thread attach/detach, request execution, and response cleanup. Rust types do not cross the boundary, panics are contained, and error status is reported separately from the PHP request outcome. See [the module design](docs/design/loadable-module.md).

## Crates

| Crate | Role | Further reading |
|---|---|---|
| `volucer-language-protocol` | Framing and client/runtime channel types for the isolated host. | [Loadable module and package contract](docs/design/loadable-module.md) |
| `volucer-plugin` | Re-exports Volucer's manifest and discovery types for the plugin's build and packaging steps. | [Repository boundary](docs/design/loadable-module.md#repository-boundary) |
| `volucer-php-sdk` | Locates and validates the PHP embed SDK. | [PHP SDKs and builds](docs/design/sdk-and-builds.md) |
| `volucer-php-ffi` | C SAPI shim, Rust engine wrapper, and host executable. | [Engine lifecycle and host modes](docs/design/engine-lifecycle.md) |
| `volucer-php-module` | Loadable module, C ABI, and package assembly. | [Loadable module and package contract](docs/design/loadable-module.md) |

## Testing and development

The default test suite requires no PHP SDK. Engine-specific tests skip when no engine is linked; CI's engine jobs set `VOLUCER_REQUIRE_PHP=1` so a missing engine cannot produce a misleading green run. `direct_load` exercises the built module and fails if it is a stub.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check

PHP_SDK_PATH=~/php-sdk-shared-8.5.13 cargo test -p volucer-php-module
PHP_SDK_PATH=~/php-sdk-static-8.5.13 cargo test -p volucer-php-ffi
PHP_SDK_PATH=~/php-sdk-shared-8.5.13 cargo run -p volucer-php-module --example direct_load
```

See [diagnostics and recovery](docs/design/diagnostics-and-recovery.md) for the engine test matrix and failure boundaries.

`rust-toolchain.toml` pins the Rust channel used by Volucer so formatting and builds use the same toolchain.

## Releasing

A `v*` tag runs the release workflow. It currently builds PHP 8.5.14 and 8.3.38 packages for ZTS and NTS on Linux, macOS, and Windows; the workflow verifies checksums and package contents before publishing. See [release workflow details](docs/maintainers/releasing.md).

## Repository boundary

| This repository | Volucer repository |
|---|---|
| PHP/Zend C shim and Rust wrapper | Plugin manifest contract and discovery |
| Loadable module and C ABI | Module loader and ABI header |
| PHP SDK build scripts and PHP conformance tests | Host-side protocol integration and `embedded_language` backend |
| `volucer-php-host` and package assembly | Routing, TLS, static files, telemetry, and process supervision |

## Documentation

| Topic | Document |
|---|---|
| Engine lifecycle, SAPI shim, and host modes | [Engine lifecycle and host modes](docs/design/engine-lifecycle.md) |
| Loadable module, ABI, and package contract | [Loadable module and package contract](docs/design/loadable-module.md) |
| SDK layouts, prerequisites, and linkage | [PHP SDKs and builds](docs/design/sdk-and-builds.md) |
| Engine diagnostics, tests, and recovery | [Diagnostics, testing, and recovery](docs/design/diagnostics-and-recovery.md) |
| Performance measurements and methodology | [Benchmarks](docs/benchmarks.md) |
| Multiple embedded engines and `dlmopen` | [Research notes](docs/research/multi-engine-dlmopen.md) |
| macOS engine behavior | [macOS notes](docs/platforms/macos.md) |
| Windows engine and package constraints | [Windows notes](docs/platforms/windows.md) |
| Release matrix and verification | [Release process](docs/maintainers/releasing.md) |

## License

MIT — see [LICENSE](LICENSE).
