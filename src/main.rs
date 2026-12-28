mod git;
mod i18n;
mod logger;
mod search;
mod ui;
mod version;

#[cfg(test)]
mod test_support;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

/// Application ID, which is also the GSettings schema ID and the name of the
/// bundled application icon. build.rs picks it: debug builds made directly with
/// Cargo get `com.markdeepwell.GitY.Devel`, so `cargo run` can run next to an
/// installed GitY, keeps its own settings and shows the development icon.
pub const APP_ID: &str = env!("GITY_APP_ID");
pub const DEVELOPER_NAME: &str = "Mark Deepwell";

fn main() -> glib::ExitCode {
    // Handle simple CLI flags before initializing GTK / GIO.
    // We intentionally avoid full argument parsing so we don't interfere with
    // `gio::Application` / GTK's built-in `--gapplication-*` flags.
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-v")
    {
        println!("{} {}", env!("CARGO_PKG_NAME"), version::app_version());
        return glib::ExitCode::SUCCESS;
    }

    // SAFETY: nothing has started a thread yet.
    unsafe { i18n::init() };

    gio::resources_register_include!("resources.gresource").expect("Failed to register resources.");

    // Set GSETTINGS_SCHEMA_DIR for development builds if not already set
    // This must be done before any Settings objects are created
    // Release builds always use the installed system schema; otherwise launching
    // the installed binary from the source tree would pick up a stale dev schema.
    // Safe to use unsafe here because we're in main() before any threads are spawned
    #[cfg(debug_assertions)]
    if std::env::var("GSETTINGS_SCHEMA_DIR").is_err() {
        // build.rs compiles schemas relative to the manifest dir, so anchor there
        // instead of the current working directory
        let schema_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join("schemas");
        if schema_dir.exists() {
            unsafe {
                std::env::set_var("GSETTINGS_SCHEMA_DIR", &schema_dir);
            }
        }
    }

    // HANDLES_COMMAND_LINE forwards every launch's arguments and working
    // directory to the primary instance, so running `gity` from a terminal
    // while GitY is already open opens the repository the command was run in,
    // not the one the first instance was started from.
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.connect_startup(|app| {
        let display = gdk::Display::default().expect("Could not get default display");

        let css_provider = gtk::CssProvider::new();
        css_provider.load_from_resource("/com/markdeepwell/gity/style.css");
        gtk::style_context_add_provider_for_display(
            &display,
            &css_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        // Make the bundled application icon available to the icon theme so it
        // resolves by name (e.g. on the welcome screen and the About dialog),
        // including in development runs where system icons aren't installed.
        gtk::IconTheme::for_display(&display).add_resource_path("/com/markdeepwell/gity/icons");

        ui::setup_shortcuts(app);
        ui::setup_app_action(app);
    });

    app.connect_command_line(|app, command_line| {
        let cwd = command_line.cwd();
        let repo_arg = repo_arg(&command_line.arguments(), cwd.as_deref());
        ui::build_ui(app, repo_arg.as_ref(), cwd.as_deref());
        glib::ExitCode::SUCCESS
    });

    // Activation without a command line (e.g. over D-Bus) has no launch
    // directory: raise an existing window, or open one without CWD auto-open.
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            ui::build_ui(app, None, None);
        }
    });

    app.run()
}

/// The repository path from a launch's arguments: the first non-flag argument,
/// resolved against the directory the command was run from.
fn repo_arg(
    arguments: &[std::ffi::OsString],
    cwd: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let arg = arguments
        .iter()
        .skip(1)
        .find(|a| !a.to_string_lossy().starts_with('-'))?;
    let path = std::path::Path::new(arg);
    Some(match cwd {
        Some(cwd) => cwd.join(path),
        None => path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::repo_arg;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn repo_arg_resolves_relative_path_against_launch_dir() {
        assert_eq!(
            repo_arg(&args(&["gity", "repo"]), Some(Path::new("/home/u/src"))),
            Some(PathBuf::from("/home/u/src/repo"))
        );
    }

    #[test]
    fn repo_arg_keeps_absolute_path_and_skips_flags() {
        assert_eq!(
            repo_arg(
                &args(&["gity", "--flag", "/abs/repo"]),
                Some(Path::new("/home/u"))
            ),
            Some(PathBuf::from("/abs/repo"))
        );
    }

    #[test]
    fn repo_arg_is_none_without_a_path() {
        assert_eq!(repo_arg(&args(&["gity"]), Some(Path::new("/x"))), None);
    }
}
