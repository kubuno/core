# Kubuno Desktop - build guide

Current framework version: `0.1.10-alpha` (`desktop/Cargo.toml`, `[workspace.package]`). Module apps pin the whole
framework with one `desktop-v<version>` git tag of this repository (see the README, "Versions and tags").

## Layout

Kubuno Desktop lives in `desktop/` of the core repository. It is **one Cargo workspace for every operating
system** (`desktop/Cargo.toml`), organised by platform: `common/` carries the framework and the complete portable
app, an OS folder only what that system does differently.

```
desktop/
├── Cargo.toml   the workspace (every OS), Cargo.lock
├── common/      portable: the framework (kubuno-desktop, -ui, -controls, -views, -views-ls, -data, -print,
│                -resources, ...), the renderer (-gfx, -raster, -fonts, -platform), the shell's app
│                (kubuno-desktop-shell-common), accounts / secrets / API client / sync engine, the sync daemon
│                (kubuno-desktop-sync), the control gallery (kubuno-desktop-gallery), assets
├── windows/     kubuno-desktop-shell (kubuno-desktop.exe), packaging/ (MSIX), tools/ (PowerShell)
├── linux/       kubuno-desktop-shell-linux: entry point (portable platform, text interface)
└── macos/       kubuno-desktop-shell-macos: entry point (portable platform, text interface)
```

The graphical shell is native Win32 and Direct2D: no web view, no Node, no bundler. The Windows front end only
builds on Windows; everything in `common/` builds on Windows, Linux and macOS.

## Prerequisites (Windows)

- Windows 10 or 11, x86-64, Rust stable with the MSVC toolchain, or Visual Studio Community with the Kubuno
  extension.
- A **native Perl on the `PATH`** (Strawberry Perl, placed before Git's own Perl). The sync engine enables SQLCipher
  by default and builds its vendored OpenSSL with Perl. The Perl bundled with Git Bash does not work (it lacks
  `Locale::Maketext::Simple` and uses MSYS paths). `PERL=C:\...\perl.exe` also works. NASM is recommended: without
  it OpenSSL is built with `no-asm` (no AES-NI, much slower encryption).
- For MSIX packaging: the Windows 10/11 SDK (`makeappx.exe`, `signtool.exe`).

## Building from Visual Studio

Open `Kubuno.Core.slnx` at the repository root. Each crate has a Kubuno Rust project (`.rsproj`, for example
`windows/kubuno-desktop-shell/Kubuno.Desktop.Shell.rsproj` and
`common/kubuno-desktop-gallery/Kubuno.Desktop.Gallery.rsproj`) built with the `Kubuno.Rust.Sdk` MSBuild SDK
(version 1.1.2, `<Project Sdk="Kubuno.Rust.Sdk/1.1.2">`). Build, run and debug work from the IDE. The same build
runs from the command line:

```powershell
& "C:\Program Files\Microsoft Visual Studio\18\Community\MSBuild\Current\Bin\MSBuild.exe" `
    Kubuno.Core.slnx -t:Build -p:Configuration=Debug -m:1 -nologo -v:m
```

`desktop/Directory.Build.props` makes the workspace-wide cargo build skip the Linux and macOS entry points on
Windows (they share the Windows binary name and would collide on the same output file).

## Building with cargo

From `desktop/`:

```powershell
cargo build --release -p kubuno-desktop-shell      # -> target\release\kubuno-desktop.exe (the shell)
cargo test  -p kubuno-desktop-shell -p kubuno-desktop-shell-common
cargo run   -p kubuno-desktop-gallery              # the control gallery, the UI reference app
cargo run   -p kubuno-desktop-shell -- --sample    # the offline sample: no server, nothing registered
pwsh ./windows/tools/build-all.ps1 -Profile release   # every app and example in one cargo run
```

`KUBUNO_SANDBOX_DIR=<folder>` moves every file of a run (configuration, accounts, secrets prefix, broker pipe)
under that folder, for tests that must not touch the real profile.

### Target directory

Use one **shared, local `CARGO_TARGET_DIR`** per machine, set in your own environment and never committed:

```powershell
setx CARGO_TARGET_DIR C:\kubuno-build\desktop-target
```

Reasons: when the sources live on a network share, the MSVC linker cannot write a PDB there (`LNK1201`); and
sharing one directory between the desktop workspace and the module repositories reuses the compiled framework
(and the long first OpenSSL build). The binaries then land in `%CARGO_TARGET_DIR%\debug` or `\release` instead of
`desktop\target`. The repository holds no `target-dir` setting (`windows/.cargo/config.toml` only documents this).
On a machine with little memory, build sequentially (`-j 1`): a parallel link can exhaust memory.

## Static linking

Every program of the workspace links the design system (`kubuno-desktop-ui`, the controls and the painting surface)
and Rust's `std` statically: an exe runs from a folder that holds only itself. The workspace sets no `rustflags`;
never add `-C prefer-dynamic` back. Module apps are released from their own repositories on their own schedule, so
no Rust DLL is shared between them (a Rust dylib has no stable ABI). The shell stays mandatory on every PC, but only
as a service dependency (account and token broker over a named pipe, sync, launcher), never as a binary one.

## Splash screen and texts

- Every app shows the shared splash (`kubuno-desktop-ui`, `splash`), centred on the monitor it starts on. Its
  credits line defaults to `splash::default_credits()`; an app may set its own.
- Source texts are **English**. Each `tx(key, "English text")` call carries its English default, and the French
  translations live in `.kbres` resource files next to it (`resources.kbres` for the English baseline,
  `resources.fr.kbres` for French), chosen from the UI culture at run time. A new text needs its French entry in
  the matching `.fr.kbres` file.

## Microsoft Store (MSIX)

Packaging lives in `windows/packaging/` (manifest, Store logos, script). `MakeAppx.exe` only runs on Windows:

```powershell
cargo build --release -p kubuno-desktop-shell        # from desktop/
cd windows/packaging
pwsh ./package-msix.ps1 -ExePath ..\..\target\release\kubuno-desktop.exe   # adjust to your CARGO_TARGET_DIR
#   -> Kubuno-Desktop.msix (unsigned, for the Store)
pwsh ./package-msix.ps1 -Sign -Thumbprint <thumbprint>   # to install locally
```

Before a Store submission, copy the `Identity/Name` and `Identity/Publisher` reserved in Partner Center into
`AppxManifest.xml`, and increment `Identity/Version` (the 4th component must stay 0).

## The sync daemon (common)

`common/kubuno-desktop-sync` is pure Rust and builds on the three desktop OSes. From `desktop/`:

```bash
cargo build --release -p kubuno-desktop-sync
bash common/build_deb.sh     # -> target/debian/*.deb + target/generate-rpm/*.rpm (Linux)
```

## The offline-sync foundation (common)

Four crates of `common/` carry the offline data sync; none depends on the UI:

| Crate | Role |
|---|---|
| `kubuno-desktop-secrets` | the OS credential store (Windows Credential Manager, macOS Keychain, Linux Secret Service) |
| `kubuno-desktop-api-client` | the typed HTTP client of the API (Kubuno Delta Protocol v1, `If-Match` / `Idempotency-Key` headers, retries) |
| `kubuno-desktop-account` | accounts (server + user id), the token owner, the token broker (named pipe / Unix socket) |
| `kubuno-desktop-sync-engine` | the local SQLite / SQLCipher database per account and app, outbox, feeds, conflicts, scheduler |

```bash
cargo test -p kubuno-desktop-secrets -p kubuno-desktop-api-client -p kubuno-desktop-account
cargo test -p kubuno-desktop-sync-engine                        # with SQLCipher (default)
cargo test -p kubuno-desktop-sync-engine --no-default-features  # plain SQLite, no OpenSSL
```

### SQLCipher: build prerequisites

`kubuno-desktop-sync-engine` enables the `sqlcipher` feature by default: the local database is encrypted (AES-256,
one key per account in the OS store). Cargo links one `libsqlite3-sys` per build, so SQLCipher also replaces the
SQLite of `rusqlite` in every program that links the engine; without a key it reads and writes plain databases.

| OS | `libsqlite3-sys` feature | Prerequisites |
|---|---|---|
| Windows (MSVC) | `bundled-sqlcipher-vendored-openssl` | a native Perl on the `PATH` (Strawberry Perl, see above); NASM recommended |
| Linux | `bundled-sqlcipher-vendored-openssl` | `perl` and `make` |
| macOS | `bundled-sqlcipher` | nothing: SQLCipher uses CommonCrypto (needs the Apple SDK, so it builds on a Mac only) |

OpenSSL's sources come from the `openssl-src` crate, so the build works offline once the crates are vendored. The
first OpenSSL build takes about 12 minutes (nmake is sequential), then it is cached in the target directory. In
CI, Strawberry Perl is preinstalled on the GitHub Windows runners.

## Linux and macOS

`linux/kubuno-desktop-shell-linux` and `macos/kubuno-desktop-shell-macos` run the portable app of `common/` with
the portable platform and the text interface (`cargo run -p kubuno-desktop-shell-linux -- --sample`). A native
window and the system services of each OS are still to be written, as implementations of the extension points of
`kubuno_desktop_shell_common::platform`. Android and iOS are not concerned here: the mobile apps live in the
`mobile/` folders of the module repositories and in `core/mobile`.
