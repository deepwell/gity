use adw::prelude::AdwDialogExt;
use gio::ActionEntry;
use gtk::{gio, prelude::*};

use super::build_ui_for_new_window;
use super::repo;
use super::search;
use super::state::AppState;
use super::ui::WindowUi;
use crate::i18n::gettext;
use crate::{APP_ID, DEVELOPER_NAME};

pub fn setup_shortcuts(app: &adw::Application) {
    app.set_accels_for_action("win.close", &["<Ctrl>W"]);
    app.set_accels_for_action("app.quit", &["<Ctrl>Q"]);
    app.set_accels_for_action("win.open", &["<Ctrl>O"]);
    app.set_accels_for_action("win.close-repo", &["<Ctrl><Shift>W", "<Alt>Left"]);
    app.set_accels_for_action("win.show-help-overlay", &["<Ctrl>question"]);
    app.set_accels_for_action("win.show-search", &["<Ctrl>F"]);
    app.set_accels_for_action("win.show-ref-filter", &["<Ctrl><Shift>F"]);
    app.set_accels_for_action("win.hide-search", &["Escape"]);
    app.set_accels_for_action("win.find-next", &["<Ctrl>G"]);
    app.set_accels_for_action("win.find-previous", &["<Ctrl><Shift>G"]);
    app.set_accels_for_action("win.refresh", &["<Ctrl>R"]);
    app.set_accels_for_action("app.new-window", &["<Ctrl>N"]);
}

pub fn install(window: &gtk::ApplicationWindow, ui: &WindowUi, state: &AppState) {
    // Hook open button to the same open action (deduped open dialog)
    let open_button = ui.open_button.clone();
    let window_for_open_btn = window.clone();
    open_button.connect_clicked(move |_| {
        let _ = gtk::prelude::WidgetExt::activate_action(&window_for_open_btn, "win.open", None);
    });

    // Actions
    let action_close = ActionEntry::builder("close")
        .activate(|window: &gtk::ApplicationWindow, _, _| {
            window.close();
        })
        .build();

    let ui_for_open_action = ui.clone();
    let state_for_open_action = state.clone();
    let action_open = ActionEntry::builder("open")
        .activate(move |window: &gtk::ApplicationWindow, _, _| {
            crate::logger::Logger::info("DEBUG: Open repository action triggered");
            repo::open_repo_dialog(
                window,
                &ui_for_open_action,
                &state_for_open_action,
                super::APP_NAME,
            );
        })
        .build();

    // Keyboard shortcuts dialog action
    let action_show_help = ActionEntry::builder("show-help-overlay")
        .activate(move |window: &gtk::ApplicationWindow, _, _| {
            let builder = gtk::Builder::from_resource("/com/markdeepwell/gity/gtk/shortcuts.ui");
            let shortcuts_dialog: adw::ShortcutsDialog = builder
                .object("help_overlay")
                .expect("Could not get shortcuts dialog");
            shortcuts_dialog.present(Some(window));
        })
        .build();

    // Search actions + wiring
    let search_controller = search::SearchController::connect(ui, state);
    let action_show_search = search_controller.action_show_search(ui);
    let action_hide_search = search_controller.action_hide_search(ui);
    let action_find_next = search_controller.action_find_next(ui, state);
    let action_find_previous = search_controller.action_find_previous(ui, state);

    // Filter the ref panel's branches, tags and stashes by name
    let ref_panel_for_filter = ui.repo_view.ref_panel.clone();
    let state_for_filter = state.clone();
    let action_show_ref_filter = ActionEntry::builder("show-ref-filter")
        .activate(move |_, _, _| {
            if state_for_filter.is_repo_loaded() {
                ref_panel_for_filter.show_filter();
            }
        })
        .build();

    // Refresh action - created as SimpleAction so we can enable/disable it based on repo state
    let action_refresh = gio::SimpleAction::new("refresh", None);
    action_refresh.set_enabled(state.is_repo_loaded());
    let ui_for_refresh_action = ui.clone();
    let state_for_refresh_action = state.clone();
    action_refresh.connect_activate(move |_, _| {
        if state_for_refresh_action.is_repo_loaded() {
            repo::refresh_repo(
                &ui_for_refresh_action,
                &state_for_refresh_action,
                super::APP_NAME,
            );
        }
    });
    window.add_action(&action_refresh);
    ui.set_refresh_action(action_refresh);

    let ui_for_close_repo_action = ui.clone();
    let state_for_close_repo_action = state.clone();
    let action_close_repo = ActionEntry::builder("close-repo")
        .activate(move |_, _, _| {
            repo::close_repo(
                &ui_for_close_repo_action,
                &state_for_close_repo_action,
                super::APP_NAME,
            );
        })
        .build();

    // About window action
    let action_about = ActionEntry::builder("about")
        .activate(|window: &gtk::ApplicationWindow, _, _| {
            let about = adw::AboutDialog::builder()
                .application_name(super::APP_NAME)
                .application_icon(APP_ID)
                .developer_name(DEVELOPER_NAME)
                .version(if cfg!(debug_assertions) {
                    format!("{}-Devel", crate::version::app_version())
                } else {
                    crate::version::app_version().to_string()
                })
                .website("https://github.com/deepwell/gity")
                .issue_url("https://github.com/deepwell/gity/issues")
                .license_type(gtk::License::Gpl30)
                // Translators: your name, optionally with an email or website,
                // for the About dialog. One translator per line.
                .translator_credits(gettext("translator-credits"))
                .build();
            about.present(Some(window));
        })
        .build();

    window.add_action_entries([
        action_close,
        action_open,
        action_show_help,
        action_show_search,
        action_show_ref_filter,
        action_hide_search,
        action_find_next,
        action_find_previous,
        action_close_repo,
        action_about,
    ]);
}

pub fn setup_app_action(app: &adw::Application) {
    let app_clone = app.clone();
    let action_new_window = ActionEntry::builder("new-window")
        .activate(move |_, _, _| {
            build_ui_for_new_window(&app_clone);
        })
        .build();

    // Close windows instead of Application::quit() so each window's
    // close_request runs (geometry + last-session-repository persistence).
    let action_quit = ActionEntry::builder("quit")
        .activate(|app: &adw::Application, _, _| {
            let windows = app.windows();
            if windows.is_empty() {
                app.quit();
                return;
            }
            for window in windows {
                window.close();
            }
        })
        .build();

    app.add_action_entries([action_new_window, action_quit]);
}
