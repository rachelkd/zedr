> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Zedr

Zedr is my personal fork of Zed for Apple Silicon. I build it on [upstream stable](https://github.com/zed-industries/zed/releases/latest) and use it as my daily editor.

## Features

- **Smooth navigation.** Follow `Ctrl-D` and `Ctrl-U` through files, multibuffer excerpts, and both sides of a split diff. Same-file definition jumps, history jumps, `gg`, and `G` scroll smoothly from your current position. Long jumps show the departure and arrival in at most 200 ms. The animation respects `reduce_motion` and yields to the wheel or trackpad.
- **Floating source previews.** Browse matches above the current editor. Scroll the full source with the trackpad or `Ctrl-B` and `Ctrl-F`. Press `Esc` to return to the same tab, cursor and scroll position. The preview shows the enclosing class and function above the highlighted match. Source rows and previews use the buffer font size. Matches in the same file scroll into view as you move through the list. **Open in tab** (⌘⌥T) keeps a location, the full reference list, or all grep results. A single definition opens directly. Navigating to a file reuses its tab, including in another pane.

The Vim shortcuts follow my LazyVim and Snacks mappings. Uppercase letters below mean Shift.

| Browse | Shortcuts |
| --- | --- |
| Definitions, references, implementations and type definitions | `gd`, `gr`, `gI`, `gy` |
| Document and workspace symbols, incoming and outgoing calls | `Space ss`, `Space sS`, `gai`, `gao` |
| Project and file diagnostics | `Space sd`, `Space sD` |
| Project files, recent files, open tabs, Git-tracked files | `Space ff`, `Space fr`, `Space fb`, `Space fg` |
| Config files, keybinding definitions, installed extension manifests | `Space fc`, `Space sk`, `Space sp` |
| Project grep, word or selection, current buffer lines, grep open buffers | `Space /`, `Space sw`, `Space sb`, `Space sB` |
| TODO comments and the narrower TODO/FIX/FIXME search | `Space st`, `Space sT` |
| Jump list, marks, file or workspace result locations, edit history | `Space sj`, `Space sm`, `Space sl`, `Space sq`, `Space su` |
| Git status, changed hunks, changes against the default branch, stashes | `Space gs`, `Space gd`, `Space gD`, `Space gS` |
| Repository, file and line commit history | `Space gl`, `Space gf`, `Space gb` |

`Space Space` also finds files, `Space ,` lists open tabs, `Space sg` searches the project, and `Space gL` opens repository history. `Space fB` shows tabs from all panes. `Space fF`, `Space fR`, `Space sG` and `Space sW` limit their searches to the active worktree. `Space sR` reopens the last picker.

Project bookmarks use the same source preview. The result-location lists show matches from the most recently active results tab. Edit history previews a change without undoing it.

## Install and update

For the first install, or to upgrade a build that asks you to download a DMG manually, quit Zed with **⌘Q** and drag **Zedr** into Applications from the [latest Zedr disk image](https://github.com/rachelkd/zedr/releases/latest/download/Zedr-arm64.dmg).

After that, Zedr checks the fork’s latest release on startup and hourly when `auto_update` is enabled. Choose **Check for Updates** to check manually, then **Restart to Update** when the download is ready. This includes Zedr fixes between upstream releases.

Zedr numbers its own releases. The major and minor versions follow upstream Zed, and each Zedr release adds one to the patch version, so Zedr 1.31.2 can be based on Zed 1.31.0 or 1.31.1. A new upstream major or minor version starts at `X.Y.0`. Each release's notes end with the upstream Zed version and commit it is based on.

Zedr uses the same `~/.config/zed` settings, keybindings, and themes as stock Zed. Both use the extensions and saved workspaces in `~/Library/Application Support/Zed`, including the stable database at `db/0-stable/db.sqlite`. Run one stable app at a time. When switching between them, match stock Zed to the upstream version in the Zedr release notes to avoid issues with database migrations. The stock CLI can open a project in Zedr with `zed --zed /Applications/Zedr.app .`.

## Develop locally

This repository is the full Zed source tree. The `zedr` branch carries my changes on top of upstream stable. Edit the Rust files directly and compare the fork with `git diff v1.31.0`. The [jump animation](crates/editor/src/element/jump_scroll.rs) and the [shared source preview](crates/picker_preview/src/picker_preview.rs) are the starting points for those features.

For a fresh checkout, clone the personal fork and add upstream.

```sh
git clone -b zedr git@github.com-personal:rachelkd/zedr.git
cd zedr
git remote add upstream git@github.com-personal:zed-industries/zed.git
```

Run `./script/build-macos` on Apple Silicon with the macOS 26 or newer SDK, Rustup, CMake and Node.js. It tests the editor, navigation pickers and updater, builds the app, and verifies its bundle identity, version, ad hoc signature and disk image. The app is in `target/aarch64-apple-darwin/release/dmg/Zedr.app` and the installer is `.build/Zedr-arm64.dmg`.

Without `ZEDR_VERSION`, the app reports the upstream version from `crates/zed/Cargo.toml`. To reproduce a release, set its version, for example `ZEDR_VERSION=1.31.1 ./script/build-macos`. Zedr shows and updates by that version, while zed.dev services and remote servers still get the upstream version.

## Release updates

The fork's release branch is `zedr`. The [Zedr release workflow](.github/workflows/zedr-release.yml) checks the latest upstream stable tag daily at 08:17 UTC, on pushes to `zedr`, and on manual dispatch. It releases when `zedr` has commits since the latest Zedr release or doesn't contain the latest upstream release. It merges upstream into a candidate, builds and tests that commit, then fast-forwards `zedr` and publishes its DMG, matching source and SHA-256 checksums as `Zedr vX.Y.Z` with the tag `vX.Y.Z-zedr.<commit>`. The notes list each new commit's `Release Notes:` bullets, or its subject if it has none, under **New features** and **Bug fixes**.

A merge conflict, failed check, concurrent branch update or newer published release stops publication. If a run fails after moving `zedr`, the next run uses the same version number, and a retry of the same commit reuses its draft. The workflow never deletes drafts, so delete stale ones by hand. A rerun with nothing new publishes nothing. If upstream changes workflow files, a repository secret named `ZEDR_RELEASE_TOKEN` can supply a fine-grained token for this fork with Contents and Workflows write access.

---

# Zed

[![Zed](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/zed-industries/zed/main/assets/badge/v0.json)](https://zed.dev)
[![CI](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml/badge.svg)](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml)

Welcome to Zed, a high-performance, multiplayer code editor from the creators of [Atom](https://github.com/atom/atom) and [Tree-sitter](https://github.com/tree-sitter/tree-sitter).

---

### Installation

On macOS, Linux, and Windows you can [download Zed directly](https://zed.dev/download) or install Zed via your local package manager ([macOS](https://zed.dev/docs/installation#macos)/[Linux](https://zed.dev/docs/linux#installing-via-a-package-manager)/[Windows](https://zed.dev/docs/windows#package-managers)).

Other platforms are not yet available:

- Web ([tracking discussion](https://github.com/zed-industries/zed/discussions/26195))

### Developing Zed

- [Building Zed for macOS](./docs/src/development/macos.md)
- [Building Zed for Linux](./docs/src/development/linux.md)
- [Building Zed for Windows](./docs/src/development/windows.md)

### Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md) for ways you can contribute to Zed.

Also... we're hiring! Check out our [jobs](https://zed.dev/jobs) page for open roles.

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

## Sponsorship

Zed is developed by **Zed Industries, Inc.**, a for-profit company.

If you’d like to financially support the project, you can do so via GitHub Sponsors.
Sponsorships go directly to Zed Industries and are used as general company revenue.
There are no perks or entitlements associated with sponsorship.
