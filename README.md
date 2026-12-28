# GitY

A simple and fast Git repository browser.
View branches, commit diffs, and search through commit messages, authors, and Git SHAs.

![Screenshot of the welcome screen](data/screenshots/welcome-screen.png)
![Screenshot of the main repository screen](data/screenshots/repository-screen.png)

## Flatpak
<a href="https://flathub.org/apps/details/com.markdeepwell.GitY">
  <img src="https://flathub.org/api/badge?svg&locale=en&light" />
</a>

## Development Setup
```bash
sudo dnf install -y gcc rust rustfmt rust-analyzer cargo gtk4-devel openssl-devel libadwaita-devel meson ninja-build gtksourceview5-devel libseccomp-devel fontconfig-devel glycin-loaders bubblewrap gettext
```

### Code Linting

This repository uses [hk](https://github.com/jdx/hk) for pre-commit checks.

Install hk (for example `cargo install hk` or your package manager), then either enable hooks (`hk install` from the repo root). Put the same `hk` binary on your `PATH` when Git runs hooks (built-in whitespace and EOF steps shell out to `hk util`), for example by adding `~/.cargo/bin` to your PATH or using a distro package.

Run the same checks without committing using `hk check` (or `hk check --all` for the whole tree). Apply auto-fixes with `hk fix`.

## Building

### Development Build and Run
To build and run the development version:
```bash
cargo run
```

Debug builds made directly with Cargo use the application ID `com.markdeepwell.GitY.Devel` and keep their settings under `/com/markdeepwell/gity-devel/`, so the development version runs alongside an installed GitY without sharing its window state or recent repositories.

### Build and Install
To build and install the current version:
```bash
./install.sh
```

This will:
- Configure a release build in `builddir-meson/` directory
- Compile the application with optimizations
- Install to the system (requires sudo for system directories)
- Compile GSettings schemas in the install location

## Translations

GitY is translated with GNU gettext.

To add a language (German in this example):
```bash
msginit -l de -i po/gity.pot -o po/de.po
echo de >> po/LINGUAS
```
Translate `po/de.po` in a text editor or an app such as [Poedit](https://poedit.net), then try it out:
```bash
LANGUAGE=de cargo run
```

After adding or changing text in the app, refresh the template and merge it into every translation. This needs gettext 0.24 or later:
```bash
meson setup builddir-meson --buildtype=release --prefix=/usr # only if it doesn't exist yet
meson compile -C builddir-meson gity-update-po
```

In the code, wrap text shown to the user in the functions from `src/i18n.rs`, and list new files that use them in `po/POTFILES.in`.
