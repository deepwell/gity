use gtk::{gio, glib, prelude::*};

use crate::APP_ID;
use crate::git::NewRefKind;
use crate::ui::RefAction;
mod actions;
mod auto_refresh;
mod diff;
pub mod recent_repos;
mod ref_ops;
mod repo;
mod search;
mod state;
mod ui;

pub use actions::{setup_app_action, setup_shortcuts};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const APP_NAME: &str = "GitY";

fn setup_window(
    application: &adw::Application,
) -> (gtk::ApplicationWindow, ui::WindowUi, state::AppState) {
    // Load GSettings
    let settings = gio::Settings::new(APP_ID);

    let window = gtk::ApplicationWindow::builder()
        .default_width(1000)
        .default_height(1000)
        .application(application)
        .title(APP_NAME)
        .build();

    #[cfg(debug_assertions)]
    window.add_css_class("devel");

    // Restore window state from GSettings
    let width = settings.int("window-width");
    let height = settings.int("window-height");
    let is_maximized = settings.boolean("is-maximized");

    window.set_default_size(width, height);
    if is_maximized {
        window.maximize();
    }
    // Build UI widgets (layout + stack views). Persistence wiring stays in this file.
    let ui = ui::WindowUi::build(window.clone(), APP_NAME);
    let app_state = state::AppState::new();
    (window, ui, app_state)
}

fn wire_window(window: &gtk::ApplicationWindow, ui: &ui::WindowUi, app_state: &state::AppState) {
    // Ref selection: switch branch or tag within the same repo (reuses tags for commit display).
    let ui_for_ref_select = ui.clone();
    let state_for_ref_select = app_state.clone();
    ui.repo_view
        .ref_panel
        .on_ref_selected(move |ref_name, ref_type| {
            // Avoid redundant reloads when selection changes programmatically.
            let current_ref = state_for_ref_select.current_ref.borrow();
            let current_type = state_for_ref_select.current_ref_type.borrow();
            if current_ref.as_deref() == Some(ref_name) && current_type.as_ref() == Some(&ref_type)
            {
                return;
            }
            drop(current_ref);
            drop(current_type);
            repo::switch_ref(
                &ui_for_ref_select,
                &state_for_ref_select,
                ref_name,
                ref_type,
            );
        });

    // Create/delete requests from the ref panel's header buttons and context menus.
    let window_for_ref_action = window.clone();
    let ui_for_ref_action = ui.clone();
    let state_for_ref_action = app_state.clone();
    ui.repo_view
        .ref_panel
        .on_ref_action(move |action| match action {
            RefAction::NewBranch => ref_ops::show_create_dialog(
                &window_for_ref_action,
                &ui_for_ref_action,
                &state_for_ref_action,
                NewRefKind::Branch,
                None,
            ),
            RefAction::NewTag => ref_ops::show_create_dialog(
                &window_for_ref_action,
                &ui_for_ref_action,
                &state_for_ref_action,
                NewRefKind::Tag,
                None,
            ),
            RefAction::Delete { name, ref_type } => ref_ops::confirm_delete(
                &window_for_ref_action,
                &ui_for_ref_action,
                &state_for_ref_action,
                &name,
                ref_type,
            ),
        });

    // "New Branch…"/"New Tag…" from a commit's context menu.
    let window_for_commit_ref = window.clone();
    let ui_for_commit_ref = ui.clone();
    let state_for_commit_ref = app_state.clone();
    ui.repo_view.commit_list.on_create_ref(move |kind, sha| {
        ref_ops::show_create_dialog(
            &window_for_commit_ref,
            &ui_for_commit_ref,
            &state_for_commit_ref,
            kind,
            Some(sha),
        )
    });

    // Wire actions + button handlers.
    actions::install(window, ui, app_state);

    // Hook up mouse back button to go to welcome screen
    let window_for_back_button = window.clone();
    let gesture = gtk::GestureClick::new();
    gesture.set_button(8); // Mouse back button
    gesture.connect_pressed(move |_, _, _, _| {
        let _ = gtk::prelude::WidgetExt::activate_action(
            &window_for_back_button,
            "win.close-repo",
            None,
        );
    });
    ui.stack.add_controller(gesture);

    // Wire recent repository click handler
    let ui_for_recent = ui.clone();
    let state_for_recent = app_state.clone();
    ui.on_recent_repo_clicked(move |sandbox_path, real_path| {
        use std::time::Instant;

        // Ignore repeated clicks: presses queued while the first load blocked
        // the main loop, or landing on the cards during the crossfade, would
        // otherwise each trigger another full repository load.
        if !ui_for_recent.is_welcome_visible() {
            return;
        }

        // If a repository is already open, reset UI state first
        if state_for_recent.current_path.borrow().is_some() {
            repo::reset_for_repo_switch(&ui_for_recent, &state_for_recent);
        }

        let started_at = Instant::now();
        ui_for_recent
            .repo_view
            .commit_paging_state
            .borrow_mut()
            .pending_first_page_log = Some((
            started_at,
            sandbox_path.clone(),
            "Open repo load -> rendered on screen".to_string(),
        ));

        recent_repos::add_recent_repo(&sandbox_path, &real_path);
        repo::load_repo(
            &ui_for_recent,
            &state_for_recent,
            APP_NAME,
            sandbox_path,
            None,
        );
        ui_for_recent.set_repo_controls_visible(true);
        ui_for_recent.show_main();
    });

    // Wire recent repository removed handler to refresh the list
    let ui_for_removed = ui.clone();
    ui.on_recent_repo_removed(move || {
        ui_for_removed.refresh_recent_repos();
    });

    // Open a dropped folder on the welcome screen (discover worktree, then load).
    let window_for_drop = window.clone();
    let ui_for_drop = ui.clone();
    let state_for_drop = app_state.clone();
    ui.on_folder_dropped(move |file| {
        repo::open_repo_from_gio_file(
            &window_for_drop,
            &ui_for_drop,
            &state_for_drop,
            APP_NAME,
            &file,
        );
    });

    // Refresh recent repos on welcome screen
    ui.refresh_recent_repos();

    // Hook diff loader to commit selection changes
    diff::connect(ui, app_state);

    // Create paned widget to allow resizing between commits list and diff view
    let main_content_paned = ui.repo_view.main_content_paned.clone();

    // Restore paned position from GSettings
    let settings = gio::Settings::new(APP_ID);
    let paned_position = settings.int("diff-paned-position");
    main_content_paned.set_position(paned_position);

    // Save paned position when it changes
    let settings_for_paned = settings.clone();
    main_content_paned.connect_position_notify(move |paned| {
        let _ = settings_for_paned.set_int("diff-paned-position", paned.position());
    });

    // Create horizontal paned to hold side panel and main content (allows resizing)
    let horizontal_paned = ui.repo_view.horizontal_paned.clone();

    // Restore ref panel width from GSettings. The key is still named
    // `branch-panel-width` from before the panel was renamed to `RefPanel`;
    // it keeps that name so users' saved widths carry over.
    let ref_panel_width = settings.int("branch-panel-width");
    horizontal_paned.set_position(ref_panel_width);

    // Save ref panel width when it changes
    let settings_for_ref_panel = settings.clone();
    horizontal_paned.connect_position_notify(move |paned| {
        let _ = settings_for_ref_panel.set_int("branch-panel-width", paned.position());
    });

    // Restore changed-files column width from GSettings
    let diff_body_paned = ui.repo_view.diff_body_paned.clone();
    diff_body_paned.set_position(settings.int("diff-file-tree-width"));

    // Save changed-files column width when it changes. Skip while the column is
    // hidden (narrow window) so the paned's fallback layout isn't persisted.
    let settings_for_file_tree = settings.clone();
    diff_body_paned.connect_position_notify(move |paned| {
        if paned
            .start_child()
            .is_some_and(|column| column.is_visible())
        {
            let _ = settings_for_file_tree.set_int("diff-file-tree-width", paned.position());
        }
    });

    // Show/hide the changed-files column from the header menu. The action is
    // backed by GSettings, so the choice persists and stays in sync across windows.
    window.add_action(&settings.create_action("show-diff-file-tree"));
    ui.repo_view
        .set_file_tree_enabled(settings.boolean("show-diff-file-tree"));
    let repo_view_for_file_tree = ui.repo_view.clone();
    settings.connect_changed(Some("show-diff-file-tree"), move |settings, key| {
        repo_view_for_file_tree.set_file_tree_enabled(settings.boolean(key));
    });

    // Reload when the repository changes on disk, if enabled from the header menu.
    window.add_action(&settings.create_action("auto-refresh"));
    auto_refresh::install(window, ui, app_state, &settings);

    // Main/welcome views are added by ui::WindowUi::build().

    // Save window state to GSettings when window is resized
    // Use an atomic bool to track if we're currently restoring to avoid saving during restore
    let restoring = Arc::new(AtomicBool::new(true));
    let settings_for_save = settings.clone();

    // Helper to save window state
    let save_state =
        |win: &gtk::ApplicationWindow, set: &gio::Settings, restoring_flag: &Arc<AtomicBool>| {
            if !restoring_flag.load(Ordering::Relaxed) {
                let _ = set.set_boolean("is-maximized", win.is_maximized());
                if !win.is_maximized() {
                    let (width, height) = win.default_size();
                    let _ = set.set_int("window-width", width);
                    let _ = set.set_int("window-height", height);
                }
            }
        };

    // Save state when window is closed
    let settings_close = settings_for_save.clone();
    let restoring_close = restoring.clone();
    let state_for_close = app_state.clone();
    let window_for_app = window.clone();
    window.connect_close_request(move |win| {
        save_state(win, &settings_close, &restoring_close);

        // Persist last-session repo only when this is the final window.
        if let Some(app) = window_for_app.application()
            && app.windows().len() == 1
        {
            if let Some(path) = state_for_close.current_path.borrow().clone() {
                recent_repos::save_last_session(&path);
            } else {
                recent_repos::clear_last_session();
            }
        }

        glib::Propagation::Proceed
    });

    // Save state periodically using a recurring timeout (every 500ms)
    let settings_timeout = settings_for_save.clone();
    let window_timeout = window.clone();
    let restoring_timeout = restoring.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
        save_state(&window_timeout, &settings_timeout, &restoring_timeout);
        glib::ControlFlow::Continue
    });

    // Save maximized state immediately when it changes
    let settings_max = settings_for_save.clone();
    let restoring_max = restoring.clone();
    window.connect_maximized_notify(move |win| {
        if !restoring_max.load(Ordering::Relaxed) {
            let _ = settings_max.set_boolean("is-maximized", win.is_maximized());
        }
    });

    // Mark that we're done restoring after the window is shown
    let restoring_realize = restoring.clone();
    window.connect_realize(move |_| {
        restoring_realize.store(false, Ordering::Relaxed);
    });
}

/// Opens a window for one launch. `launch_dir` is the working directory of the
/// command that asked for the window (which, for a second `gity` run while the
/// app is open, is not this process's working directory).
pub fn build_ui(
    application: &adw::Application,
    repo_path_from_args: Option<&std::path::PathBuf>,
    launch_dir: Option<&std::path::Path>,
) {
    let (window, ui, app_state) = setup_window(application);
    wire_window(&window, &ui, &app_state);

    // If a repo path was provided via command-line args, load it
    if let Some(path) = repo_path_from_args
        && path.exists()
    {
        use std::time::Instant;
        if let Err(e) = crate::git::validate_repository(path) {
            repo::show_repo_error(&window, path, &e.to_string());
            ui.set_repo_controls_visible(false);
            ui.show_welcome();
        } else {
            let started_at = Instant::now();
            ui.repo_view
                .commit_paging_state
                .borrow_mut()
                .pending_first_page_log = Some((
                started_at,
                path.clone(),
                "Open repo from CLI arg -> rendered on screen".to_string(),
            ));

            recent_repos::add_recent_repo(path, path);
            ui.set_repo_controls_visible(true);
            ui.show_main();
            repo::load_repo(&ui, &app_state, APP_NAME, path.clone(), None);
        }
        window.present();
        return;
    }

    // Auto-open the repository the command was run from, if any
    if let Some(launch_dir) = launch_dir
        && repo::maybe_load_repo_from_dir(&window, &ui, &app_state, APP_NAME, launch_dir)
    {
        window.present();
        return;
    }

    // Restore the repository that was open when the last window closed
    if let Some((sandbox_path, real_path)) = recent_repos::load_last_session() {
        use std::time::Instant;
        let started_at = Instant::now();
        ui.repo_view
            .commit_paging_state
            .borrow_mut()
            .pending_first_page_log = Some((
            started_at,
            sandbox_path.clone(),
            "Restore last-session repo -> rendered on screen".to_string(),
        ));

        recent_repos::add_recent_repo(&sandbox_path, &real_path);
        ui.set_repo_controls_visible(true);
        ui.show_main();
        repo::load_repo(&ui, &app_state, APP_NAME, sandbox_path, None);
        window.present();
        return;
    }

    ui.set_repo_controls_visible(false);
    ui.show_welcome();
    window.present();
}

pub fn build_ui_for_new_window(application: &adw::Application) {
    let (window, ui, app_state) = setup_window(application);
    wire_window(&window, &ui, &app_state);

    // New windows always start on welcome screen (skip CWD auto-open)
    ui.set_repo_controls_visible(false);
    ui.show_welcome();

    window.present();
}
