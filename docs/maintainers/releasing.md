# Release process

Release workflow and artifact details are verified in `.github/workflows/release.yml`.

## Release workflow

A tag `v*` on this repository runs `.github/workflows/release.yml`, which builds the installable
packages and attaches them to a GitHub Release. Until the OBS `volucer-php-plugin` package has a PHP
SDK to build against (OBS build VMs have no network), this is the distribution channel.

- The plugin is versioned independently of Volucer: the tag is the plugin version (`v0.1.0-rc.1`)
  and a preflight step refuses a tag that does not match the workspace `version` in `Cargo.toml`.
  The Volucer release the plugin is built against is pinned separately by the `volucer-module` and
  `volucer-worker` `tag =` lines (currently `v0.10.0-rc.5`).
- Matrix: PHP `8.5.14` and `8.3.38`, flavours `zts` and `nts`, on `ubuntu-latest`,
  `ubuntu-24.04-arm` and `windows-2022` — 12 jobs. **macOS is a separate job per architecture**
  (`macos-latest` for `aarch64-apple-darwin`, `macos-15-intel` for `x86_64-apple-darwin`) that
  builds all four combinations in a loop, so a release has 2 macOS jobs rather than 8: the Free plan
  allows 5 concurrent macOS jobs, and 8 queued jobs used to be cancelled for lack of a runner,
  blocking the release until it was re-run. The runner label must name the architecture the build
  produces (`cargo build --lib` builds for the host; nothing passes `--target`), and the names are
  not symmetric: `macos-latest`/`macos-26` are arm64, `macos-15-intel`/`macos-26-intel` are Intel.
  - On Linux and macOS the SDK is built from source in the job (`scripts/build-php-sdk.sh`);
    macOS uses Homebrew as the package provider (`/opt/homebrew` or `/usr/local`) and MacPorts
    (`/opt/local`) when that is what the host has. The macOS job builds its own PHP tree per
    combination and exports `PHP_SDK_PATH` each time, so cargo relinks the module against the new
    engine; its timeout is 180 minutes because each Intel package takes 18–28 minutes.
  - On Windows both zips are downloaded by `scripts/build-php-sdk.ps1`, which knows the toolset
    tag each branch is published under: `vs17` for 8.5, `vs16` for 8.3.
- Each package is a directory `php-<version>-<flavour>/` assembled by `examples/package`:
  `plugin.toml`, `volucer_php.so`/`.dll`/`.dylib`, the engine beside it (`libphp.so`, `libphp.dylib`
  or `php8ts.dll`/`php8.dll`), `opcache.so`/`php_opcache.dll` for the PHP versions that build
  OPcache as a shared extension (8.3 and 8.4 — 8.5 has it builtin and ships nothing), and for `nts`
  the `volucer-php-host` executable, with `SUMS` over all of it. Archives are named
  `volucer-php-<php>-<flavour>-<target>.tar.gz` (Linux and macOS) or `.zip` (Windows), with a
  `.sha256` beside each.
- The release is created as a draft, then a `verify` job downloads the published assets, checks the
  checksums, unpacks every archive into its own directory, installs the `volucer` CLI from the pinned
  Volucer release, runs `volucer plugin verify` on each package, and checks the manifest fields and the
  NTS host's `$ORIGIN` runpath (running the x86_64 host from the package with no `LD_LIBRARY_PATH`).
  Only then does `publish` flip the draft to a release. A suffix (`-rc.1`) marks it a pre-release.
- `volucer plugin install <package-dir> /opt/volucer/plugins` installs a package; the installed
  directory is named from the manifest (`<language>-<runtime>`, for example `php-8.5.14`). The command
  ships in the `volucer` binary; from a Volucer checkout it runs as
  `cargo run -p volucer -- plugin install ...`.

Two Windows details the job has to get right, both measured:

- **The engine directory must be on `PATH`.** The host links `php8ts.dll` as a shared object, and
  Windows resolves a DLL's dependencies against the process search order;
  `LOAD_WITH_ALTERED_SEARCH_PATH` adds only the *module's* directory. Without it every load fails
  with a bare `LoadLibraryExW failed` that names no missing file.
- **`direct_load` must report `linked=1`.** The suites skip on a stub module and
  `VOLUCER_REQUIRE_PHP` catches that, but asserting the loaded engine's identity is what makes "the
  build was linked" a checked fact rather than an assumption.

Two limits are worth stating rather than discovering:

- **Two PHP versions, not every version.** The release carries `8.5.14` and `8.3.38`. A newer patch of
  a branch is a matrix edit; a new branch needs a pin in `scripts/build-php-sdk.ps1` (which maps
  version to the windows.php.net toolset tag) and is otherwise the same.
- **CI runs Linux and Windows; macOS is built by the release workflow but has no engine CI job.**
  The `php-engine` suites still run only on Linux and Windows, because the only Mac available is a
  developer machine rather than a runner. It is no longer untested, though: the engine is built,
  linked and serving requests on macOS 12.7.6 (Intel), and doing so found three defects that a
  Linux-only suite could not have. See [experiments/macos/MACOS.md](../../experiments/macos/MACOS.md) and
  the "macOS" section below. The ordinary `CI` job still tests the crate there with no engine linked.
