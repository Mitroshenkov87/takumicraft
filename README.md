<p align="center">
  <img src="docs/brand/takumicraft-wordmark.svg" alt="TakumiCraft" width="360">
</p>

<p align="center">
  <img src="assets/app-icon/hicolor/256x256/apps/io.github.mitroshenkov87.takumicraft.png" width="128" height="128" alt="TakumiCraft icon: a mason's trowel laying a brick wall">
</p>

<h1 align="center">TakumiCraft</h1>

<p align="center">
  [![declauded](https://raw.githubusercontent.com/delip/declauded/main/declauded.svg)](https://github.com/delip/declauded)
</p>

<p align="center">
  <b>See how any website, app or game works, then have AI build your own version.</b><br>
  Open-source reverse-engineering and rebuild workbench in Rust.<br>
  <i>Takumi</i> (匠) means master craftsman.
</p>

<p align="center">
  <img alt="License: Apache 2.0-NC" src="https://img.shields.io/badge/license-Apache%202.0--NC-3a3a3a?style=flat-square">
  <img alt="100% Rust" src="https://img.shields.io/badge/100%25-Rust-b7410e?style=flat-square&logo=rust">
  <img alt="Status: experimental fork" src="https://img.shields.io/badge/status-experimental%20fork-FF5A1F?style=flat-square">
</p>

> **TakumiCraft is based on [Craft Anything](https://github.com/storytold/craft-anything) by the ArtCraft team,
> modified by Aleksandr Mitroshenkov.** It is an independent, unofficial fork. It is not made,
> endorsed or supported by the ArtCraft team, and it uses none of their names, logos or icons as its own.
> Upstream license (MIT OR Apache-2.0) is kept.

## Why we made this

We downloaded the earlier Craft and found no way to connect **Kimi Code** as a builder, so we built that.
Local models were a hot topic, so we added them our way — TakumiCraft's own **llama.cpp** engine
and a Local AI tab, without importing another app's settings.

We did this before the upstream release / refactor that ArtCraft has been talking about. Treat this
repository as a **prototype or sketch of ideas**: the Craft developers may never use the code;
it is here to show what could be added.

**Provided AS IS, without warranty of any kind.** See the [Apache 2.0-NC license](LICENSE).

## What's different from Craft Anything

| | TakumiCraft |
|---|---|
| Builders | **Kimi Code CLI**, **Grok Build**, and other Agent CLIs over ACP |
| Local AI | Settings → Local AI — the program's **own llama.cpp** (nothing sent away) |
| Devices | Phone / firmware work; red **at your own risk** only for irreversible phone actions (root, flash, unlock, wipe), off by default; CLI `--yes-irreversible` |
| Assets | By default the **connected AI** makes pictures and 3D models first; fal.ai is the fallback |
| Modes | Clean room / Deep |
| Native decompilers | Ghidra stays for Deep mode. **Zword** is a second engine for fast whole-binary decompilation, built from a pinned commit when you ask |
| UI | Two standard button sizes; flat-vector branding (trowel and wall) |
| CLI | `takumicraft-cli` matches the desktop app |
| Start | Starts from zero; never imports Craft Anything settings |

## Screenshots

<p align="center">
  <img src="docs/screenshots/0.8.0-main-light.png" alt="TakumiCraft 0.8.0 main window, light theme" width="49%">
  &nbsp;
  <img src="docs/screenshots/0.8.0-main-dark.png" alt="TakumiCraft 0.8.0 main window, dark theme" width="49%">
  <br><sub>TakumiCraft 0.8.0 on Windows: the main window in the light and dark themes.</sub>
</p>

<p align="center">
  <img src="docs/screenshots/0.8.0-about-light-top.png" alt="Settings, About: version, declauded badge and Apache 2.0-NC license" width="70%">
  <br><sub>Settings → About: the version, the declauded badge and the Apache 2.0-NC license.</sub>
</p>

<p align="center">
  <img src="docs/screenshots/0.8.0-installer-welcome.png" alt="TakumiCraft 0.8.0 Setup welcome page" width="49%">
  &nbsp;
  <img src="docs/screenshots/0.8.0-installer-license-apache-2.0-nc.png" alt="TakumiCraft Setup license page showing the Apache 2.0-NC license" width="49%">
  <br><sub>The Windows installer: welcome page and the Apache 2.0-NC license agreement.</sub>
</p>

## TakumiCraft 0.8.0 for Windows

TakumiCraft 0.8.0 follows Craft Anything 0.8.0 (upstream commit `fa670de0`). It carries the new
TakumiCraft name everywhere, the Apache 2.0-NC license in the repository, the installer and the
About tab, and the declauded badge.

### Install or upgrade (Windows x64 MSI)

1. Get `takumicraft-0.8.0-windows-x64.msi` and `SHA256SUMS.txt`. The binaries are not code-signed,
   so Windows SmartScreen may show a warning.
2. Check the download (PowerShell): `Get-FileHash .\takumicraft-0.8.0-windows-x64.msi -Algorithm SHA256`
   and compare it with `SHA256SUMS.txt`.
3. Run the MSI, accept the Apache 2.0-NC license and install to the default folder. To install
   quietly: `msiexec /i takumicraft-0.8.0-windows-x64.msi /qn`.
4. To upgrade, run the 0.8.0 MSI over the installed version (0.7.1 or earlier). It replaces the
   previous version in place and keeps one entry in Installed apps. Settings in
   `%APPDATA%\takumicraft` are kept.
5. Start **TakumiCraft** from the Start menu, or use `takumicraft-cli` from the command line.

The portable zip `takumicraft-0.8.0-windows-x64-portable.zip` needs no installation.

The latest published release is [TakumiCraft 0.7.1 for Windows (x64)](https://github.com/Mitroshenkov87/takumicraft/releases/tag/v0.7.1).

## Example: Color Lines

[`examples/color-lines`](examples/color-lines) is a classic Color Lines desktop game (9×9, eframe/egui)
**generated by Kimi Code through TakumiCraft**. Licensed under Apache 2.0-NC, like this repository.

```sh
cd examples/color-lines && cargo run --release
```

## Build from source

Stable Rust toolchain. From the repository root:

```sh
cargo build --release -p takumicraft -p takumicraft-cli
cargo run --release -p takumicraft
```

Does **not** replace Craft Anything and never reads `%APPDATA%\craft-anything`.

## Status

Experimental fork / early prototype. This version follows Craft Anything 0.8.0
(upstream commit `fa670de0`) and adds Zword beside Ghidra.
Used daily on Windows 11. macOS, Linux and FreeBSD packaging is inherited from upstream and untested here.

**Responsible use.** Use TakumiCraft on software you own or are allowed to examine. It never
bypasses DRM, logins or anti-cheat.

## License and credits

TakumiCraft and its modifications are licensed under **Apache 2.0-NC** ([LICENSE](LICENSE), https://no-claude.com/), while upstream Craft Anything by ArtCraft is licensed under MIT OR Apache-2.0 (see [NOTICE](NOTICE) and [ATTRIBUTION.md](ATTRIBUTION.md)).

Based on Craft Anything by the ArtCraft team: Copyright (c) 2026 ArtCraft Team and the Craft Anything
contributors ([CONTRIBUTORS.md](CONTRIBUTORS.md)). Modifications Copyright (c) 2026 Aleksandr
Mitroshenkov. Notices: [NOTICE](NOTICE). Bundled fonts and icons: [ATTRIBUTION.md](ATTRIBUTION.md).

"Craft Anything" and "ArtCraft" name the original project and its makers only. The TakumiCraft
icon and wordmark are original work for this fork (`assets/app-icon/LICENSE.txt`).

See also [CHANGES.md](CHANGES.md) for a detailed changelog of the fork.
