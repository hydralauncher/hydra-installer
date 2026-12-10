<div align="center">

[<img src="https://raw.githubusercontent.com/hydralauncher/hydra/refs/heads/main/resources/icon.png" width="144"/>](https://github.com/hydralauncher/hydra)

  <h1 align="center">Hydra Installer</h1>

  <p align="center">
    <strong>The quickest way to get <a href="https://github.com/hydralauncher/hydra-neo">Hydra</a> on Windows. One small app that downloads the latest Hydra release, checks it and installs it for you.</strong>
  </p>

[![build](https://img.shields.io/github/actions/workflow/status/hydralauncher/hydra-installer/build-native.yml)](https://github.com/hydralauncher/hydra-installer/actions)
[![release](https://img.shields.io/github/v/release/hydralauncher/hydra-installer)](https://github.com/hydralauncher/hydra-installer/releases)

<img src="./docs/screenshot.png" alt="Hydra Installer" width="640"/>

</div>

## Download

1. Download `hydra-installer.exe` from the [latest release](https://github.com/hydralauncher/hydra-installer/releases/latest).
2. Run it and click **Install Hydra**.

That's it. The installer finds the newest version of Hydra, downloads it, checks its
signature and installs it in your user folder. When it says **All done**, open Hydra from
the window, your desktop or the Start menu.

To uninstall, go to **Settings > Apps > Installed apps** and pick **Hydra Neo**. Your
library, saves and settings stay on your PC.

Requires Windows 10 or 11 (64-bit).

## Features

- **Always up to date**: downloads the latest Hydra release every time, so you never install an old version
- **Verified**: installs only a release whose signature and checksum match what Hydra published
- **No administrator needed**: installs for your Windows account only, with desktop and Start menu shortcuts and an entry in Installed apps
- **Tiny and self-contained**: a single file under 1 MB, with nothing else to install
- **Clean reinstall**: optionally move data from a previous Hydra installation to the Recycle Bin before installing, so you can still restore it
- **Speaks your language**: every language Hydra supports, picked from your Windows settings
- **Helpful errors**: if something goes wrong (no internet, low disk space, Hydra still open), it tells you what happened and how to fix it
- **Runs anywhere**: works on any PC, even without a dedicated graphics card

## Verify your download

Each release lists the SHA-256 of `hydra-installer.exe` and carries a build provenance
attestation, which proves the file was built by this repository's GitHub Actions. With
the [GitHub CLI](https://cli.github.com):

```powershell
gh attestation verify hydra-installer.exe --repo hydralauncher/hydra-installer
```

## Translations

Want to see the installer in your language, or improve a translation? The installer's text lives in [hydra-locales](https://github.com/hydralauncher/hydra-locales), in the `installer/` folder, shared with the rest of Hydra. See [CONTRIBUTING.md](CONTRIBUTING.md#translations) for how it gets here.

## Build from source and contributing

You need [Rust](https://rustup.rs) and the Visual Studio C++ Build Tools on Windows. The translations are a submodule:

```powershell
git clone --recursive https://github.com/hydralauncher/hydra-installer.git
cd hydra-installer
cargo build --release
```

Everything else, including tests, debug flags and how the code is organized, is in [CONTRIBUTING.md](CONTRIBUTING.md).

## Contributors

<a href="https://github.com/hydralauncher/hydra-installer/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=hydralauncher/hydra-installer" />
</a>
