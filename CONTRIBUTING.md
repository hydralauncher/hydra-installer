# Contributing to Hydra Installer

Hydra Installer is a single native Windows x64 executable. Rust owns the window and
installer state; Direct2D/DirectWrite draw the interface on Direct3D 11, with WARP
software fallback. The executable uses Windows system libraries and requires no
separate runtime.

## Requirements

- Stable Rust with the `x86_64-pc-windows-msvc` target
- Visual Studio C++ Build Tools with the Windows SDK

GNU builds also work with a compatible MinGW toolchain.

## Building

```powershell
cargo build --release --target x86_64-pc-windows-msvc --locked
```

The output is `target/x86_64-pc-windows-msvc/release/hydra-installer.exe`, which can be
distributed directly. The MSVC CRT is linked statically.

CI builds every push and pull request and fails if the executable reaches 10,000,000
bytes. For `v*` tags it publishes the executable to GitHub Releases with a `.sha256`
file and a signed build provenance attestation (see [Releasing](#releasing)).

## Checks and tests

Run these before opening a pull request. CI runs the first three.

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

Opt-in tests that need the network or a launch fixture:

```powershell
cargo test live_release_lookup -- --ignored
cargo test --release live_install_into_temporary_folder -- --ignored
rustc tests/fixtures/harmless.rs -o target/harmless.exe
$env:HYDRA_LAUNCH_FIXTURE = (Resolve-Path target/harmless.exe).Path
cargo test shell_fixtures -- --ignored
```

Default tests never touch Hydra data, install anything or launch programs; they unpack,
swap and link only inside their own temporary directories. The shell test recycles
only its own disposable temporary directory and launches the harmless fixture. The
network tests read the public release feed; the install test also downloads the
current Windows build (about 100 MB) and unpacks it into a temporary directory.
`tests/fixtures/neo-releases.json` is a saved copy of the feed, signed with the real
key.

## Debug flags

| Flag | Effect |
| --- | --- |
| `--software` | Force the WARP software renderer |
| `--lang <code>` | Override the Windows language with a translation's code, such as `fr` or `pt-BR` |
| `--preview <state>` | Render one state at a fixed animation time, with no networking |
| `--time <seconds>` | Animation time for `--preview` |
| `--capture <file.bmp>` | Save the previewed frame and exit |
| `--uninstall [--quiet]` | Remove Hydra Neo (what Installed apps runs); `--quiet` shows no dialogs |
| `--updated [/S]` | Install as an update of the Electron app (what its updater runs); `/S` shows no window |

`--preview` states: `download`, `install` (unpacking), `done` (All done), `checkbox`,
`checked`, `error` (Hydra still running) or `error-<kind>` with the kind's
key from `model::Kind::key`, such as `error-offline` or `error-disk_full`. The `--time` value also picks the "While you wait"
feature shown in `download` and `install` (five seconds each).

The README screenshot comes from:

```powershell
hydra-installer.exe --preview checkbox --lang en --time 4 --capture screenshot.bmp
```

## Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | Window, input and startup |
| `src/render.rs` | Direct2D/DirectWrite rendering |
| `src/model.rs` | Installer state, release feed verification and error kinds |
| `src/platform.rs` | Networking, downloads, installing, shortcuts, cleanup and launching |
| `src/unzip.rs` | Unpacking the release zip |
| `src/uninstall.rs` | `--uninstall`: removing Hydra Neo |
| `src/log.rs` | The log file and crash capture |
| `src/update.rs` | `--updated`: replacing the Electron app when its updater runs the installer |
| `src/language.rs` | Picking the translation and its writing direction |
| `build.rs` | Windows resources, and the table of embedded translations |
| `assets/` | Logo and icon, embedded in the executable |
| `assets/locales/` | The translations, one JSON file per language |

## Translations

Each language is one file in `assets/locales`, named by its code: `fr.json`,
`pt-BR.json`. Strings are grouped by screen (`install`, `uninstall`, `errors`), keys
are snake_case, and `{{name}}` marks a value filled in at run time. Each error has
an `errors.<kind>_title` and an `errors.<kind>_body`.

`build.rs` embeds every file in `assets/locales`, English first, so the installer has
exactly the languages that folder has. Nothing else lists them. The build fails if a
file is not valid JSON or lacks a key that `en.json` has.

To change or add a string, or add a language:

1. Edit the files, or copy `en.json` to `<code>.json` and translate it. Keep the
   keys and the `{{placeholders}}` as they are.
2. A new key goes in every file, and needs code that reads it, through `language::tr`.
3. Check the result with `--preview checkbox --lang <code>` and a few `--preview error-<kind>`
   states, since longer translations can wrap.

The Windows user language picks the translation: the same code (`pt-BR`), else the
first with the same language (`pt-AO` gets `pt-BR`), else English. DirectWrite picks
fonts for scripts Segoe UI lacks (Chinese, Japanese, Korean) by the language's
Windows locale. Right-to-left languages, as Windows reports them (Arabic, Persian),
mirror the text column and the uninstall dialogs.

## How it behaves

- The fixed window is 860 × 500 logical pixels and scales per monitor. Windows 11
  rounds its corners.
- The background portal is drawn procedurally: light streaks spiral out of the logo,
  about twice as fast while installing, faster still when Hydra opens,
  slower while the pointer is over them, and red on errors. Speed changes follow a
  curve: speeding up starts slowly and builds momentum, slowing down glides. On WARP or the Basic Render
  Driver the bloom pass is skipped and frames are presented at half rate.
- Text uses Segoe UI from the system font collection, so no font is embedded.
- Install Hydra downloads, verifies and installs Hydra Neo, then shows All done with
  an Open Hydra button. While it works, the column shows the byte count, the
  percentage and a progress bar.
- The release comes from hydra-api's `GET /neo/releases` (`model::RELEASES_URL`):
  the signed manifests of the newest stable release and prerelease. Each manifest's
  Ed25519 signature must match `model::RELEASE_KEY`, the same public key Neo's own
  updater uses (hydra-neo's `HYDRA_UPDATE_PUBLIC_KEY` variable); if that key is
  rotated, update it here. The stable release is preferred, else the prerelease;
  pulled versions and halted rollouts are skipped. The installer takes the
  `windows`/`x64`/`zip` artifact.
- The zip is downloaded to a unique temporary directory as a `.part` file. Its size
  and SHA-512 (Windows CNG) must match the manifest before it is unpacked
  (`src/unzip.rs`: stored and deflated entries, Zip64, either path separator, and
  no entry may leave the destination).
- When a later step fails (Hydra is open, the disk is full), the verified zip is kept
  for the rest of that installer run, so Try again does not download it again
  (`platform::Kept`). It is used only if the release feed still lists the same SHA-512
  and the file still matches it; it is deleted when the install succeeds, when the
  release itself is the problem, and when the installer closes. A download that was
  interrupted is not resumed: it starts over.
- Hydra Neo installs per user, without elevation, to `%LOCALAPPDATA%\Programs\Hydra Neo`,
  the folder its own updater then updates in place. The zip is unpacked beside it
  first; an existing install is renamed aside only once the new one is complete, and
  put back if the swap fails (usually because Hydra is open). `Hydra Neo.lnk`
  shortcuts on the desktop and in the Start menu point at `Hydra Neo.exe`.
- An install and an uninstall never interleave (`platform::Lock`): each holds
  `Hydra Neo.lock` in the programs folder, a file only one process can have open and
  that Windows deletes when its holder closes it or dies. The install holds it from
  the swap until the shortcuts and the installed-apps entry are written; the
  uninstall, for all it removes. Each waits up to 30 seconds for the other.
- A swap that was interrupted between its two renames (a crash, a power cut) leaves no
  `Hydra Neo` folder, only its `.old-*` copy. The next install or uninstall puts the
  newest complete copy back (`platform::recover`) before it sweeps leftovers.
- The installer copies itself into the app folder as `Uninstall Hydra.exe` and
  lists Hydra Neo under `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\HydraNeo`
  (name, icon, folder, size, `UninstallString` and `QuietUninstallString`; no version,
  since Neo updates itself). Neo's updater replaces only the files in its releases, so
  the uninstaller survives updates.
- `--uninstall` asks first, then renames the app folder aside, so while Hydra is open
  nothing is removed. A running program can't be deleted, but Windows lets it be
  renamed, so the uninstaller moves itself out of that folder into a
  `HydraInstaller-uninstall-*` folder in Temp (`uninstall::step_out`; if Temp is on
  another drive, a `Hydra Neo.removing-*` folder in the programs folder), then
  deletes the rest, both shortcuts and the installed-apps entry. Neo's data folder
  stays. The uninstaller starts no process and runs no shell command.
- Each install (once Install Hydra is clicked) and each uninstall sweeps what earlier
  runs left behind (`platform::sweep`): `HydraInstaller-uninstall-*` folders at once
  (an uninstaller that is still running can't be deleted), and, once a day old,
  `HydraInstaller-download-*` and `HydraInstaller-assets-*` folders in Temp and
  interrupted `Hydra Neo.partial-*`, `.old-*` and `.removing-*` folders in the
  programs folder. The programs folder is
  skipped while an install or an uninstall holds the lock. An uninstall also removes
  `.old-*` copies, before the app itself, so none is put back afterwards; one it can't
  move stops the uninstall with the app untouched.
- The Electron app (Hydra 4) can update to Hydra Neo through this installer: its
  updater runs the executable that `latest.yml` lists in the latest release of
  `hydralauncher/hydra`, with the arguments an NSIS setup takes. `--updated` opens the
  window, installs at once and opens Hydra. `--updated /S`, after the user quit the
  Electron app, shows nothing: it installs, then runs `Hydra Neo.exe --replace-electron`,
  which removes the Electron app and exits. If something fails, the Electron app stays,
  its updater tries again the next time it quits, and the reason is in the log.
  A `ReplacesElectron` value in the
  installed-apps entry marks that this was done, so later runs download nothing.
- The installer starts only one program: Hydra Neo (ShellExecuteEx, from All done; a
  plain process start for `--replace-electron`).
  It never starts a copy of itself, `cmd` or any other console program, so no console
  window can appear.
- The language follows the Windows user language, with English fallback (see
  [Translations](#translations)). There is no language menu.
- Open Hydra starts Hydra Neo and keeps the installer open until Hydra's window has
  taken the foreground (or the user switched away, or 15 seconds passed). Closing
  sooner would let the window behind the installer come forward, and Hydra would
  open underneath it.
- The window opens centered on the monitor the pointer is on, at that monitor's
  scale, and asks for the foreground once (`SetForegroundWindow`). It is never
  topmost, so Windows and antivirus prompts can appear above it.
- Only the release feed and the download use the network, through WinHTTP and the
  system proxy and certificate store. The UI opens offline.
- Starting the installer (without `--updated`) changes nothing on disk; it only checks whether Neo's data
  folders exist. Files are written, swept or recycled only once Install Hydra is
  clicked. The log is written earlier only when something fails.
- Every install, update and uninstall is logged to `HydraInstaller.log` in Temp
  (`src/log.rs`), in the line format of Hydra Neo's logs: the installer and Windows
  versions, the graphics card, each step, and every failure with its raw message.
  Runs add to the same file; once it is over 1 MiB, the next run renames it to
  `HydraInstaller.old.log`. Lines are held in memory until there is something to write
  them for. Panics are logged with their place in the code, and crashes outside Rust
  (a graphics driver, for example) with the exception code, module and offset. Nothing
  is sent anywhere. The file can hold paths with the Windows user name.
- Optional cleanup sends Neo's data folder, `hydra-neo` in Roaming AppData, to the
  Recycle Bin, and `hydralauncher-native` too, the folder installs the Neo betas
  started keep using. The Electron app's `hydralauncher` folder is left alone,
  because Neo imports it.
- Failures come back as a category plus the raw message (`model::Kind`): Hydra still
  running (a file in the data folder is held open, so the shell aborts the recycle),
  cleanup failed, offline, unreachable, server error, bad release data, failed
  verification, interrupted, disk full, file error, install failed, launch failed, or
  unknown. The logo turns red and the column
  shows the title and plain-language explanation from `errors.<kind>_title` and
  `errors.<kind>_body` in the translations,
  then the raw message.
  The Install button becomes Try again, and cleanup failures add Install anyway, which
  unticks the cleanup option and starts.
- Closing while installing hides the window and cancels the worker, which removes its
  download and unpacked files; an existing install stays as it was. Unpacking stops
  within a 64 KiB chunk, also in the middle of a large file. The process
  finishes when any pending WinHTTP operation returns (30-second I/O timeout). If Hydra
  fails to open from All done, Try again opens it again.
- Tab and Shift+Tab navigate; Enter and Space activate; Escape clears the focus.
  Dragging the background moves the window.

## Assets

The SVG lives in `assets/`, and `logo.png` is a 2× rasterization of it. The renderer
tints the logo red for errors, so there is no separate error artwork.

`assets/app.rc` and `assets/app.manifest` are templates: `build.rs` stamps them with
the version from `Cargo.toml`, so the executable's file details (company, product,
description, version) and its manifest always match the package.

UI changes ship in a new executable release.

## Releasing

Releases are code-signed by HYDRA SOFTWARE LTDA, the name on its OV certificate from
SSL.com, through eSigner: the key stays in SSL.com's cloud, so there is no USB token.
The `sign` job of `.github/workflows/build-native.yml` does it, with four secrets of
the `release` environment. hydra-api's infrastructure code manages that environment,
its secrets and the `v*` tag rule (`infra/pulumi/hydra/github/installer.ts`):

- `ES_USERNAME` and `ES_PASSWORD`: the SSL.com account that holds the certificate.
- `ES_CREDENTIAL_ID`: the eSigner credential ID of the certificate.
- `ES_TOTP_SECRET`: the secret shown beside the QR code when eSigner was set up,
  base64-encoded (the infrastructure code converts it from base32). Generating a new
  QR code replaces it.

Together these sign anything as HYDRA SOFTWARE LTDA, so:

- The `release` environment needs a maintainer's approval for each run and accepts
  only `v*` tags, and only admins can push `v*` tags. Approve a run only for a tag
  you meant to release.
- The `sign` job only downloads, signs, verifies and uploads: no other code runs
  where the credentials are.
- Every action in the workflow is pinned to a commit. Move a pin only after reading
  what changed.
- Change the password and TOTP secret if anyone who could read them leaves.

Without the secrets, or once the certificate or the eSigner subscription lapses, the
release fails instead of shipping unsigned. Published files stay valid after the
certificate expires, because their signatures are timestamped. A certificate lasts
at most 458 days; the current one expires on 9 December 2027.

Windows SmartScreen and Smart App Control trust a signed file more as its publisher
builds reputation, so:

- **Release rarely.** The installer always installs the newest Hydra Neo, so a Neo
  release never needs a new installer. Ship one only when the installer changes.
- **Never pack the executable** (UPX or similar): packers are a known cause of false
  positives.

To release, bump `version` in `Cargo.toml` and push a `v<version>` tag, then approve the
`sign` job in the Actions tab. Then:

1. Check the published file: in its Properties, Digital Signatures shows HYDRA SOFTWARE LTDA,
   and `gh attestation verify hydra-installer.exe --repo hydralauncher/hydra-installer`
   passes.
2. Upload it to [VirusTotal](https://www.virustotal.com). For any engine that flags it,
   use that vendor's false-positive form.
3. If Defender flags it, submit it to Microsoft as a software developer at
   <https://www.microsoft.com/wdsi/filesubmission> (free, with a Microsoft account),
   choosing "Incorrect detection".
