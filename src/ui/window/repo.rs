use gtk::{gio, glib, prelude::*};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::git::{self, RefClassification};
use crate::i18n::{gettext, gettext_f};
use crate::logger::Logger;
use crate::ui::RefType;

use super::recent_repos;
use super::state::AppState;
use super::ui::WindowUi;

/// What the file portal thread reports: the chosen folder's sandbox and real
/// paths, or an error message.
type PortalResult = Result<(PathBuf, PathBuf), String>;

fn ref_type_from_classification(c: RefClassification) -> RefType {
    match c {
        RefClassification::Branch => RefType::Branch,
        RefClassification::Remote => RefType::Remote,
        RefClassification::Tag => RefType::Tag,
        RefClassification::Stash => RefType::Stash,
    }
}

/// The (name, sha) of `ref_name` when it is a stash, for the commit list chip.
fn stash_head(path: &Path, ref_name: &str) -> Option<(String, String)> {
    if !git::is_stash_ref(ref_name) {
        return None;
    }
    git::resolve_ref_sha(path, ref_name).map(|sha| (ref_name.to_string(), sha))
}

pub fn show_repo_error(window: &gtk::ApplicationWindow, path: &Path, error: &str) {
    let dialog = gtk::AlertDialog::builder()
        .message(gettext("Not a Git repository"))
        .detail(format!(
            "{}\n\n{error}",
            gettext_f(
                "“{path}” is not a Git repository.",
                &[("path", &path.to_string_lossy())]
            ),
        ))
        .build();
    dialog.show(Some(window));
}

pub fn load_repo(
    ui: &WindowUi,
    state: &AppState,
    app_name: &str,
    path: PathBuf,
    ref_name: Option<String>,
) {
    load_repo_with_selection(ui, state, app_name, path, ref_name, None);
}

/// Like `load_repo`, but additionally requests that the commit with the given
/// SHA be selected once it appears in the loaded commits. This is used by
/// `refresh_repo` to preserve the user's selected commit across a refresh.
pub fn load_repo_with_selection(
    ui: &WindowUi,
    state: &AppState,
    app_name: &str,
    path: PathBuf,
    ref_name: Option<String>,
    initial_selection_sha: Option<String>,
) {
    if let Err(e) = git::validate_repository(&path) {
        Logger::error(&format!("Failed to open repository: {}", e));
        close_repo(ui, state, app_name);
        return;
    }

    *state.current_path.borrow_mut() = Some(path.clone());
    // Fingerprint before reading any refs, so a change made while loading
    // still differs from it and triggers another auto-refresh.
    *state.loaded_fingerprint.borrow_mut() = git::repo_state_fingerprint(&path).ok();

    // Reading every tag takes a while in a repository with many of them
    // (~50 ms for the Linux kernel's ~900), so it runs in the background
    // while the commits load, and the tags fill in when it finishes.
    let generation = state.begin_load();
    load_tags_in_background(ui, state, path.clone(), generation);

    // Commits (and the first-commit diff) load asynchronously. Start from a
    // blank diff so a leftover empty-state placeholder cannot flash during
    // the welcome→repo crossfade.
    ui.repo_view.reset_diff(None);

    let mut effective_ref = ref_name.unwrap_or_else(|| git::default_branch_ref(&path));

    // If the requested branch doesn't exist (e.g., was deleted), fall back to "main"
    if !git::branch_exists(&path, &effective_ref) {
        let default_branch = git::default_branch_ref(&path);
        if git::branch_exists(&path, &default_branch) {
            effective_ref = default_branch;
            Logger::info(&format!(
                "Branch not found, falling back to default branch: {}",
                effective_ref
            ));
        } else {
            effective_ref = "HEAD".to_string();
            Logger::error("No valid branch found, using HEAD");
        }
    }

    // Pre-set current ref so programmatic selection doesn't trigger redundant reloads.
    *state.current_ref.borrow_mut() = Some(effective_ref.clone());
    *state.current_ref_type.borrow_mut() = Some(ref_type_from_classification(git::classify_ref(
        &path,
        &effective_ref,
    )));

    *state.loaded_view.borrow_mut() = git::view_fingerprint(&path, &effective_ref).ok();

    // Update header title with the repository name and current branch/ref.
    let folder_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .or_else(|| path.to_str())
        .map_or_else(|| gettext("Unknown"), str::to_string);
    ui.set_repo_title(&folder_name, &effective_ref);
    set_commit_chips(ui, &path, &effective_ref);

    let on_selection_missing: Option<Box<dyn Fn()>> = initial_selection_sha.as_ref().map(|_| {
        let ui = ui.clone();
        let ref_name = effective_ref.clone();
        Box::new(move || {
            ui.show_toast(&gettext_f(
                "The selected commit is no longer on {name}. Showing the latest commit.",
                &[("name", &ref_name)],
            ));
        }) as Box<dyn Fn()>
    });

    ui.repo_view.commit_list.load_commits(
        path.clone(),
        effective_ref.clone(),
        initial_selection_sha,
        on_selection_missing,
        {
            let current_ref = state.current_ref.clone();
            move |ref_name| {
                *current_ref.borrow_mut() = Some(ref_name);
            }
        },
    );

    load_ref_panel(ui, &path, &effective_ref);
    state.notify_repo_changed();
}

/// Show the chips that mark where the upstream, the main branch and the
/// viewed stash point in the commit list of `ref_name`.
fn set_commit_chips(ui: &WindowUi, path: &Path, ref_name: &str) {
    let commit_list = &ui.repo_view.commit_list;
    commit_list.set_upstream(git::get_branch_upstream(path, ref_name));
    // Show the "main" chip when viewing a different branch.
    commit_list.set_branch_head(git::get_main_branch_head(path, ref_name));
    commit_list.set_stash_head(stash_head(path, ref_name));
}

/// Fill the ref panel's branches, remotes and stashes and select `ref_name`.
/// Tags are loaded separately, by `load_tags_in_background`.
fn load_ref_panel(ui: &WindowUi, path: &Path, ref_name: &str) {
    let checked_out_branch = git::checked_out_branch_name(path);
    let branches = match git::get_local_branches(path.to_str().unwrap()) {
        Ok(b) => b,
        Err(e) => {
            Logger::error(&format!("Error reading branches: {}", e));
            Vec::new()
        }
    };

    let remote_branches = match git::get_remote_branches(path.to_str().unwrap()) {
        Ok(b) => b,
        Err(e) => {
            Logger::error(&format!("Error reading remote branches: {}", e));
            Vec::new()
        }
    };

    let stashes = match git::get_stash_list(path) {
        Ok(s) => s,
        Err(e) => {
            Logger::error(&format!("Error reading stashes: {}", e));
            Vec::new()
        }
    };

    ui.repo_view.ref_panel.update_refs(
        &branches,
        &remote_branches,
        &stashes,
        checked_out_branch.as_deref(),
        Some(ref_name),
    );
    let _ = ui.repo_view.ref_panel.select_ref(ref_name);
}

/// Read the repository's tags off the main thread, then show them as commit
/// list chips and in the ref panel, unless another load (or a close) has
/// started since. Until then the previous tags stay shown, so a refresh
/// keeps a viewed tag selected and doesn't empty the Tags section.
fn load_tags_in_background(ui: &WindowUi, state: &AppState, path: PathBuf, generation: u64) {
    let ui = ui.clone();
    let state = state.clone();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || git::get_repo_tags(&path)).await;
        if !state.is_current_load(generation) {
            return;
        }
        match result {
            Ok(Ok(tags)) => {
                ui.repo_view.commit_list.set_tags(tags.by_commit);
                ui.repo_view.ref_panel.set_tags(&tags.list);
            }
            Ok(Err(e)) => Logger::error(&format!("Error loading tags: {}", e)),
            Err(_) => Logger::error("Loading tags panicked"),
        }
    });
}

/// Switch to a different branch or tag within the same repository.
///
/// This is more efficient than `load_repo` as it only reloads the commit list,
/// reusing already-loaded tags (which are global to the repository).
pub fn switch_ref(ui: &WindowUi, state: &AppState, ref_name: &str, ref_type: RefType) {
    let Some(path) = state.current_path.borrow().clone() else {
        Logger::error("Cannot switch ref: no repository loaded");
        return;
    };

    // Update current ref state
    *state.current_ref.borrow_mut() = Some(ref_name.to_string());
    *state.current_ref_type.borrow_mut() = Some(ref_type);

    // Reflect the newly selected branch/tag in the header subtitle.
    ui.set_repo_subtitle(ref_name);

    // Reload only the commit list (tags are already loaded and don't change per-ref)
    *state.loaded_view.borrow_mut() = git::view_fingerprint(&path, ref_name).ok();
    set_commit_chips(ui, &path, ref_name);
    ui.repo_view
        .commit_list
        .load_commits(path, ref_name.to_string(), None, None, {
            let current_ref = state.current_ref.clone();
            move |ref_name| {
                *current_ref.borrow_mut() = Some(ref_name);
            }
        });
}

pub fn open_repo_dialog(
    window: &gtk::ApplicationWindow,
    ui: &WindowUi,
    state: &AppState,
    app_name: &str,
) {
    // Check if a file portal dialog is already active
    let is_active = *state.file_portal_active.borrow();

    if is_active {
        Logger::debug("Dialog already active, returning early");
        return;
    }

    // Mark dialog as active
    *state.file_portal_active.borrow_mut() = true;

    let window_for_dialog = window.clone();
    let ui_for_dialog = ui.clone();
    let state_for_dialog = state.clone();
    let app_name = app_name.to_string();

    // Use ashpd file portal to open a folder
    // Use the shared Tokio runtime from AppState to ensure proper DBus connection management
    // Use a channel to send results back to the main thread
    let (tx, rx) = std::sync::mpsc::channel::<PortalResult>();

    // Clone the shared runtime for use in the background thread
    let shared_runtime = state.tokio_runtime.clone();

    std::thread::spawn(move || {
        shared_runtime.block_on(async {
            use ashpd::desktop::file_chooser::SelectedFiles;
            use tokio::time::{Duration as TokioDuration, timeout};

            let request_builder = SelectedFiles::open_file()
                .directory(true)
                .title(gettext("Select Repository").as_str())
                .modal(true);

            // Add a 60 second timeout to detect if the dialog never appears
            let result = match timeout(TokioDuration::from_secs(60), request_builder.send()).await {
                Ok(result) => result,
                Err(_) => {
                    let _ = tx.send(Err(
                        "File portal dialog timed out - it may not have appeared".to_string(),
                    ));
                    return;
                }
            };

            match result {
                Ok(request) => {
                    match request.response() {
                        Ok(files) => {
                            // Get the first selected file/folder
                            let uris = files.uris();
                            if let Some(uri) = uris.first() {
                                Logger::debug(&format!("Got URI: {}", uri));
                                // Convert URI to path - Url implements Display/Debug, convert to string
                                let uri_str = uri.to_string();
                                let file = gio::File::for_uri(&uri_str);
                                if let Some(paths) = paths_from_gio_file(&file) {
                                    let _ = tx.send(Ok(paths));
                                } else {
                                    let _ = tx.send(Err("Failed to get path from URI".to_string()));
                                }
                            } else {
                                // User cancelled or no file selected - send cancellation message
                                let _ = tx.send(Err("Dialog cancelled".to_string()));
                            }
                        }
                        Err(e) => {
                            // User cancelled or error occurred - always send a message
                            let error_msg = format!("File portal error: {}", e);
                            let _ = tx.send(Err(error_msg));
                        }
                    }
                }
                Err(e) => {
                    // Failed to open portal - always send a message
                    let _ = tx.send(Err(format!("Failed to open file portal: {}", e)));
                }
            }
        });
    });

    // Poll for the result on the main thread using glib timeout
    // Wrap receiver in Arc<Mutex> so it can be shared across closures
    let rx_shared = Arc::new(Mutex::new(rx));
    let window_for_poll = window_for_dialog.clone();
    let ui_for_poll = ui_for_dialog.clone();
    let state_for_poll = state_for_dialog.clone();
    let app_name_for_poll = app_name.clone();

    // Track when we started polling for timeout detection
    let poll_start_time = Instant::now();
    let poll_start_time_shared = Arc::new(Mutex::new(poll_start_time));

    poll_file_portal_result(
        rx_shared,
        poll_start_time_shared,
        &window_for_poll,
        &ui_for_poll,
        &state_for_poll,
        &app_name_for_poll,
    );
}

fn poll_file_portal_result(
    rx: Arc<Mutex<std::sync::mpsc::Receiver<PortalResult>>>,
    poll_start_time: Arc<Mutex<Instant>>,
    window: &gtk::ApplicationWindow,
    ui: &WindowUi,
    state: &AppState,
    app_name: &str,
) {
    // Check for timeout (90 seconds max - longer than the 60s timeout in background thread)
    let elapsed = {
        let start_guard = poll_start_time.lock().unwrap();
        start_guard.elapsed()
    };

    if elapsed > Duration::from_secs(90) {
        Logger::debug("Polling timeout reached (90s), clearing flag and stopping");
        *state.file_portal_active.borrow_mut() = false;
        return;
    }

    let result = {
        let rx_guard = rx.lock().unwrap();
        rx_guard.try_recv()
    };

    match result {
        Ok(Ok((sandbox_path, real_path))) => {
            Logger::debug(&format!(
                "Received success: sandbox={:?}, real={:?}",
                sandbox_path, real_path
            ));
            // Clear the active flag
            *state.file_portal_active.borrow_mut() = false;

            // Validate repository
            if let Err(e) = git::validate_repository(&sandbox_path) {
                show_repo_error(window, &sandbox_path, &e.to_string());
                return;
            }

            // If a repository is already open, reset any repo-specific UI/state first
            if state.current_path.borrow().is_some() {
                reset_for_repo_switch(ui, state);
            }

            let started_at = Instant::now();
            ui.repo_view
                .commit_paging_state
                .borrow_mut()
                .pending_first_page_log = Some((
                started_at,
                sandbox_path.clone(),
                "Open repo load -> rendered on screen".to_string(),
            ));

            recent_repos::add_recent_repo(&sandbox_path, &real_path);
            load_repo(ui, state, app_name, sandbox_path, None);
            ui.set_repo_controls_visible(true);
            ui.show_main();
        }
        Ok(Err(e)) => {
            // Clear the active flag on error (including cancellation)
            *state.file_portal_active.borrow_mut() = false;
            Logger::error(&format!("File portal error: {}", e));
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            // Result not ready yet, poll again
            let window_for_retry = window.clone();
            let ui_for_retry = ui.clone();
            let state_for_retry = state.clone();
            let app_name_for_retry = app_name.to_string();
            let rx_for_retry = rx.clone();
            let poll_start_time_for_retry = poll_start_time.clone();

            glib::timeout_add_local_once(std::time::Duration::from_millis(50), move || {
                poll_file_portal_result(
                    rx_for_retry,
                    poll_start_time_for_retry,
                    &window_for_retry,
                    &ui_for_retry,
                    &state_for_retry,
                    &app_name_for_retry,
                );
            });
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            // Channel disconnected - clear the flag and stop polling
            *state.file_portal_active.borrow_mut() = false;
            Logger::error("File portal channel disconnected");
        }
    }
}

/// Where a refresh should land when the viewed ref may have moved or gone.
#[derive(Debug, PartialEq, Eq)]
enum RefreshTarget {
    /// The ref still exists (a stash may have been renumbered).
    Ref(String),
    /// The ref no longer exists; fall back to the default branch.
    Gone,
}

/// Resolve the ref being viewed before a refresh. Stash indices shift as
/// stashes are pushed and dropped, so a stash is followed by its commit SHA
/// rather than its `stash@{N}` name.
fn refresh_target(path: &Path, ref_name: &str, stash_sha: Option<&str>) -> RefreshTarget {
    if git::is_stash_ref(ref_name) {
        let renamed = stash_sha.and_then(|sha| {
            git::get_stash_list(path)
                .ok()?
                .into_iter()
                .find(|s| s.sha == sha)
        });
        return match renamed {
            Some(stash) => RefreshTarget::Ref(stash.name),
            None => RefreshTarget::Gone,
        };
    }
    // HEAD is always there, but doesn't resolve until the first commit.
    if ref_name == "HEAD" || git::branch_exists(path, ref_name) {
        RefreshTarget::Ref(ref_name.to_string())
    } else {
        RefreshTarget::Gone
    }
}

pub fn refresh_repo(ui: &WindowUi, state: &AppState, app_name: &str) {
    let path_opt = state.current_path.borrow().clone();
    let mut ref_opt = state.current_ref.borrow().clone();
    if let Some(path) = path_opt {
        // Capture the currently selected commit SHA so we can keep it
        // focused across the refresh (if it still exists on the ref).
        let mut selected_sha = ui.repo_view.commit_list.selected_commit_sha();

        if let Some(ref_name) = ref_opt.clone() {
            let stash_sha = ui.repo_view.commit_list.stash_head().map(|(_, sha)| sha);
            match refresh_target(&path, &ref_name, stash_sha.as_deref()) {
                RefreshTarget::Ref(name) => ref_opt = Some(name),
                RefreshTarget::Gone => {
                    let fallback = git::default_branch_ref(&path);
                    let message = if git::is_stash_ref(&ref_name) {
                        gettext_f(
                            "The stash you were viewing no longer exists. Showing {fallback}.",
                            &[("fallback", &fallback)],
                        )
                    } else {
                        gettext_f(
                            "“{name}” no longer exists. Showing {fallback}.",
                            &[("name", &ref_name), ("fallback", &fallback)],
                        )
                    };
                    ui.show_toast(&message);
                    // The old selection belongs to the old ref; don't also
                    // report it missing from the fallback branch.
                    ref_opt = None;
                    selected_sha = None;
                }
            }
        }

        // Clear diff UI before refreshing to avoid showing stale data
        // from the old commit list (especially important after commit amend)
        ui.repo_view.reset_diff(None);

        let started_at = Instant::now();
        ui.repo_view
            .commit_paging_state
            .borrow_mut()
            .pending_first_page_log = Some((
            started_at,
            path.clone(),
            "Refresh repo load -> rendered on screen".to_string(),
        ));
        load_repo_with_selection(ui, state, app_name, path, ref_opt, selected_sha);
    }
}

/// Catch up with refs changed outside the app. When the viewed ref still
/// shows the same commits (another branch moved, a fetch updated remotes, a
/// tag or stash was added), only the ref panel and the commit list's chips
/// are updated, so the commit list, its selection and the diff stay as they
/// are. Otherwise this reloads like `refresh_repo`.
pub fn refresh_changed_refs(ui: &WindowUi, state: &AppState, app_name: &str) {
    let Some(path) = state.current_path.borrow().clone() else {
        return;
    };
    let Some(viewed) = state.current_ref.borrow().clone() else {
        refresh_repo(ui, state, app_name);
        return;
    };

    // Fingerprint before reading any refs, as `load_repo_with_selection`
    // does, so a change made meanwhile triggers another refresh.
    let fingerprint = git::repo_state_fingerprint(&path).ok();
    let stash_sha = ui.repo_view.commit_list.stash_head().map(|(_, sha)| sha);
    let ref_name = match refresh_target(&path, &viewed, stash_sha.as_deref()) {
        RefreshTarget::Ref(name) => name,
        RefreshTarget::Gone => {
            refresh_repo(ui, state, app_name);
            return;
        }
    };
    let view = git::view_fingerprint(&path, &ref_name).ok();
    if view.is_none() || view != *state.loaded_view.borrow() {
        Logger::info("Auto-refresh: viewed ref changed, reloading");
        refresh_repo(ui, state, app_name);
        return;
    }

    Logger::info("Auto-refresh: other refs changed, updating refs only");
    *state.loaded_fingerprint.borrow_mut() = fingerprint;
    if ref_name != viewed {
        // The viewed stash was renumbered.
        *state.current_ref.borrow_mut() = Some(ref_name.clone());
        ui.set_repo_subtitle(&ref_name);
    }
    let generation = state.begin_load();
    load_tags_in_background(ui, state, path.clone(), generation);
    set_commit_chips(ui, &path, &ref_name);
    load_ref_panel(ui, &path, &ref_name);
}

pub fn close_repo(ui: &WindowUi, state: &AppState, app_name: &str) {
    state.clear_repo();
    ui.reset_title(app_name);
    ui.set_repo_controls_visible(false);
    ui.refresh_recent_repos();
    ui.show_welcome();

    // Tear down the repo view after the welcome crossfade so the outgoing
    // frame is still the real repository, not an empty-state placeholder.
    let ui = ui.clone();
    let state = state.clone();
    let delay_ms = ui.stack.transition_duration().saturating_add(50);
    glib::timeout_add_local_once(Duration::from_millis(delay_ms.into()), move || {
        if state.current_path.borrow().is_none() {
            reset_repo_view(&ui);
        }
    });
}

pub fn reset_for_repo_switch(ui: &WindowUi, state: &AppState) {
    // Clear the old repo state; `load_repo` will set the new path.
    state.clear_repo();
    reset_repo_view(ui);
}

/// Clear commit/branch/search/diff widgets. Used when leaving a repository or
/// switching to a different one. Does not show an empty-state message: those
/// flash during the welcome↔repo crossfade.
fn reset_repo_view(ui: &WindowUi) {
    ui.repo_view.commit_list.clear();
    ui.repo_view
        .ref_panel
        .update_refs(&[], &[], &[], None, None);
    ui.repo_view.ref_panel.set_tags(&[]);
    ui.repo_view.ref_panel.hide_filter();

    ui.repo_view.search_bar.set_search_mode(false);
    ui.repo_view.search_entry.set_text("");
    ui.repo_view.search_status_label.set_text("");

    ui.repo_view.reset_diff(None);
}

/// Convert a local `GFile` (from the file portal or a drop) into the sandbox
/// path used for Git operations and the host path used for display/recents.
fn paths_from_gio_file(file: &gio::File) -> Option<(PathBuf, PathBuf)> {
    let sandbox_path = file.path()?;
    let real_path = file
        .query_info(
            "xattr::document-portal.host-path",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|info| info.attribute_as_string("xattr::document-portal.host-path"))
        .map(PathBuf::from)
        .unwrap_or_else(|| sandbox_path.clone());
    Some((sandbox_path, real_path))
}

/// If `path` resolved to `repo_root` (possibly an ancestor), map a companion
/// path (such as the host path in a sandbox) onto that same repository root.
fn paths_for_discovered_repo(
    path: &Path,
    companion: &Path,
    repo_root: &Path,
) -> (PathBuf, PathBuf) {
    let path: PathBuf = path.components().collect();
    let companion: PathBuf = companion.components().collect();
    let repo_root: PathBuf = repo_root.components().collect();

    if path == companion {
        return (repo_root.clone(), repo_root);
    }

    let companion_root = match path.strip_prefix(&repo_root) {
        Ok(relative) if relative.as_os_str().is_empty() => companion,
        Ok(relative) => {
            let mut companion_root = companion;
            for _ in relative.components() {
                if !companion_root.pop() {
                    return (repo_root.clone(), repo_root);
                }
            }
            companion_root
        }
        Err(_) => companion,
    };
    (repo_root, companion_root)
}

/// Open a repository from a dropped (or otherwise provided) folder URI.
///
/// Discovers the worktree root from `file`, then loads it the same way as
/// opening from a CLI path.
pub fn open_repo_from_gio_file(
    window: &gtk::ApplicationWindow,
    ui: &WindowUi,
    state: &AppState,
    app_name: &str,
    file: &gio::File,
) {
    let Some((sandbox_path, real_path)) = paths_from_gio_file(file) else {
        show_repo_error(
            window,
            &PathBuf::from(file.uri().as_str()),
            &gettext("Only local folders can be opened."),
        );
        return;
    };

    let Some(repo_root) = git::discover_repository_root(&sandbox_path) else {
        show_repo_error(
            window,
            &sandbox_path,
            &gettext("No Git repository was found in this folder or its parents."),
        );
        return;
    };

    if let Err(e) = git::validate_repository(&repo_root) {
        show_repo_error(window, &repo_root, &e.to_string());
        return;
    }

    let (sandbox_root, real_root) =
        paths_for_discovered_repo(&sandbox_path, &real_path, &repo_root);

    if state.current_path.borrow().is_some() {
        reset_for_repo_switch(ui, state);
    }

    let started_at = Instant::now();
    ui.repo_view
        .commit_paging_state
        .borrow_mut()
        .pending_first_page_log = Some((
        started_at,
        sandbox_root.clone(),
        "Open repo from dropped folder -> rendered on screen".to_string(),
    ));

    recent_repos::add_recent_repo(&sandbox_root, &real_root);
    load_repo(ui, state, app_name, sandbox_root, None);
    ui.set_repo_controls_visible(true);
    ui.show_main();
}

pub fn maybe_load_repo_from_dir(
    window: &gtk::ApplicationWindow,
    ui: &WindowUi,
    state: &AppState,
    app_name: &str,
    launch_dir: &Path,
) -> bool {
    // If launched from a terminal, auto-open the launch directory if it is
    // inside a Git repository (worktree root preferred).
    if let Some(repo_root) = git::discover_repository_root(launch_dir)
        && repo_root.exists()
    {
        if let Err(e) = git::validate_repository(&repo_root) {
            show_repo_error(window, &repo_root, &e.to_string());
            ui.set_repo_controls_visible(false);
            ui.show_welcome();
            return false;
        }

        let started_at = Instant::now();
        ui.repo_view
            .commit_paging_state
            .borrow_mut()
            .pending_first_page_log = Some((
            started_at,
            repo_root.clone(),
            "Auto-open repo from CWD -> rendered on screen".to_string(),
        ));

        let branch = git::checked_out_branch_name(&repo_root);
        // For non-portal access, real_path and sandbox_path are the same
        recent_repos::add_recent_repo(&repo_root, &repo_root);
        ui.set_repo_controls_visible(true);
        ui.show_main();
        load_repo(ui, state, app_name, repo_root, branch);
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestRepo;

    #[test]
    fn refresh_target_follows_stash_when_renumbered() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        let viewed = tr.stash("a.txt", "two\n", "viewed", None).to_string();
        // A new stash pushes the viewed one from stash@{0} to stash@{1}.
        tr.stash("a.txt", "three\n", "newer", None);

        assert_eq!(
            refresh_target(tr.path(), "stash@{0}", Some(&viewed)),
            RefreshTarget::Ref("stash@{1}".to_string())
        );
    }

    #[test]
    fn refresh_target_reports_dropped_stash_even_if_index_is_reused() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.stash("a.txt", "two\n", "older", None);
        let viewed = tr.stash("a.txt", "three\n", "viewed", None).to_string();
        tr.drop_stash(0);

        // stash@{0} still exists, but it is a different stash.
        assert_eq!(
            refresh_target(tr.path(), "stash@{0}", Some(&viewed)),
            RefreshTarget::Gone
        );
    }

    #[test]
    fn refresh_target_reports_deleted_branch() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        assert_eq!(
            refresh_target(tr.path(), "main", None),
            RefreshTarget::Ref("main".to_string())
        );
        assert_eq!(refresh_target(tr.path(), "gone", None), RefreshTarget::Gone);
    }

    #[test]
    fn refresh_target_keeps_head_without_commits() {
        let tr = TestRepo::new();
        assert_eq!(
            refresh_target(tr.path(), "HEAD", None),
            RefreshTarget::Ref("HEAD".to_string())
        );
    }

    #[test]
    fn paths_for_discovered_repo_uses_root_when_path_and_companion_match() {
        let repo = PathBuf::from("/home/me/proj");
        let nested = repo.join("src");
        let (sandbox, real) = paths_for_discovered_repo(&nested, &nested, &repo);
        assert_eq!(sandbox, repo);
        assert_eq!(real, repo);
    }

    #[test]
    fn paths_for_discovered_repo_keeps_host_path_when_drop_is_the_repo() {
        let sandbox = PathBuf::from("/run/user/1000/doc/abc");
        let host = PathBuf::from("/home/me/proj");
        let (sandbox_root, real_root) = paths_for_discovered_repo(&sandbox, &host, &sandbox);
        assert_eq!(sandbox_root, sandbox);
        assert_eq!(real_root, host);
    }

    #[test]
    fn paths_for_discovered_repo_walks_host_path_when_drop_is_nested() {
        let sandbox_root = PathBuf::from("/run/user/1000/doc/abc");
        let sandbox_nested = sandbox_root.join("src");
        let host_nested = PathBuf::from("/home/me/proj/src");
        let (sandbox, real) =
            paths_for_discovered_repo(&sandbox_nested, &host_nested, &sandbox_root);
        assert_eq!(sandbox, sandbox_root);
        assert_eq!(real, PathBuf::from("/home/me/proj"));
    }

    #[test]
    fn paths_from_gio_file_uses_local_path_when_no_portal_xattr() {
        let dir = tempfile::tempdir().unwrap();
        let file = gio::File::for_path(dir.path());
        let (sandbox, real) = paths_from_gio_file(&file).unwrap();
        assert_eq!(sandbox, real);
        assert_eq!(sandbox, dir.path());
    }
}
