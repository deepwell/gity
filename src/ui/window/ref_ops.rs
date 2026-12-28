//! Dialogs for creating branches and tags and for deleting branches, tags,
//! and stashes. Requests come from the ref panel (see `RefAction`).

use adw::prelude::*;

use crate::git::{self, NewRefKind};
use crate::i18n::{gettext, gettext_f};
use crate::ui::RefType;
use crate::ui::ref_panel::sort_tags;

use super::APP_NAME;
use super::repo;
use super::state::AppState;
use super::ui::WindowUi;

/// Ask for the name (and, for tags, an optional message) of a new branch or
/// tag, then create it at `target_sha` when given, else at the selected commit
/// or, failing that, at the tip of the viewed ref.
pub fn show_create_dialog(
    window: &gtk::ApplicationWindow,
    ui: &WindowUi,
    state: &AppState,
    kind: NewRefKind,
    target_sha: Option<String>,
) {
    let Some(path) = state.current_path.borrow().clone() else {
        return;
    };
    let target_sha = target_sha
        .or_else(|| {
            // With the uncommitted row selected, fall through to the ref's tip.
            ui.repo_view
                .commit_list
                .selected_commit_sha()
                .filter(|sha| !git::is_worktree_id(sha))
        })
        .or_else(|| {
            let current_ref = state.current_ref.borrow().clone()?;
            git::resolve_ref_sha(&path, &current_ref)
        });
    let Some(target_sha) = target_sha else {
        ui.show_toast(&match kind {
            NewRefKind::Branch => gettext("There is no commit to create the branch at"),
            NewRefKind::Tag => gettext("There is no commit to create the tag at"),
        });
        return;
    };

    let heading = match kind {
        NewRefKind::Branch => gettext("New Branch"),
        NewRefKind::Tag => gettext("New Tag"),
    };
    let dialog = adw::AlertDialog::new(Some(&heading), None);

    let fields = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let name_row = adw::EntryRow::builder()
        .title(gettext("Name"))
        .activates_default(true)
        .build();
    fields.append(&name_row);
    let message_row = (kind == NewRefKind::Tag).then(|| {
        let row = adw::EntryRow::builder()
            .title(gettext("Message (optional)"))
            .activates_default(true)
            .build();
        fields.append(&row);
        row
    });

    let summary = git::get_commit_metadata(&path.to_string_lossy(), &target_sha)
        .map(|m| m.commit_message.lines().next().unwrap_or("").to_string())
        .unwrap_or_default();
    let target_label = gtk::Label::builder()
        .label(gettext_f(
            // Translators: where a new branch or tag will be created: the
            // commit's short SHA and the first line of its message.
            "At {sha} {summary}",
            &[("sha", short_sha(&target_sha)), ("summary", &summary)],
        ))
        .halign(gtk::Align::Start)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["dim-label", "caption"])
        .build();
    let error_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .visible(false)
        .css_classes(["error", "caption"])
        .build();

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .build();
    content.append(&fields);
    content.append(&target_label);
    content.append(&error_label);
    dialog.set_extra_child(Some(&content));

    dialog.add_responses(&[
        ("cancel", &gettext("Cancel")),
        ("create", &gettext("Create")),
    ]);
    dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("create"));
    dialog.set_close_response("cancel");
    dialog.set_response_enabled("create", false);

    // Validate as the user types. An empty name only disables Create; the
    // "Name is required" message would be noise before anything is typed.
    let dialog_for_validate = dialog.clone();
    let path_for_validate = path.clone();
    name_row.connect_changed(move |row| {
        let name = row.text();
        let result = git::validate_new_ref_name(&path_for_validate, kind, &name);
        dialog_for_validate.set_response_enabled("create", result.is_ok());
        match result {
            Err(message) if !name.is_empty() => {
                error_label.set_label(&message);
                error_label.set_visible(true);
            }
            _ => error_label.set_visible(false),
        }
    });

    let ui = ui.clone();
    let state = state.clone();
    let name_row_for_response = name_row.clone();
    dialog.connect_response(Some("create"), move |_, _| {
        let name = name_row_for_response.text().to_string();
        let message = message_row
            .as_ref()
            .map(|row| row.text().trim().to_string())
            .filter(|message| !message.is_empty());
        let result = match kind {
            NewRefKind::Branch => git::create_branch(&path, &name, &target_sha),
            NewRefKind::Tag => {
                // Normalize like `git tag -m` (trailing newline, no stray whitespace).
                let message = message.map(|m| git2::message_prettify(m, None)).transpose();
                message.and_then(|message| {
                    git::create_tag(&path, &name, &target_sha, message.as_deref())
                })
            }
        };
        match result {
            Ok(()) => {
                repo::refresh_repo(&ui, &state, APP_NAME);
                let args = [("name", name.as_str())];
                ui.show_toast(&match kind {
                    NewRefKind::Branch => gettext_f("Created branch “{name}”", &args),
                    NewRefKind::Tag => gettext_f("Created tag “{name}”", &args),
                });
            }
            Err(e) => {
                let args = [("error", e.message())];
                ui.show_toast(&match kind {
                    NewRefKind::Branch => gettext_f("Couldn't create branch: {error}", &args),
                    NewRefKind::Tag => gettext_f("Couldn't create tag: {error}", &args),
                });
            }
        }
    });

    dialog.set_focus(Some(&name_row));
    dialog.present(Some(window));
}

/// Ask for confirmation, then delete a local branch, tag, or stash.
pub fn confirm_delete(
    window: &gtk::ApplicationWindow,
    ui: &WindowUi,
    state: &AppState,
    name: &str,
    ref_type: RefType,
) {
    let Some(path) = state.current_path.borrow().clone() else {
        return;
    };

    let (heading, body, stash_sha) = match ref_type {
        RefType::Branch => {
            let body = if git::is_branch_merged_into_head(&path, name) {
                gettext_f("“{name}” will be permanently deleted.", &[("name", name)])
            } else if let Some(into) = git::checked_out_branch_name(&path) {
                gettext_f(
                    "“{name}” will be permanently deleted. It has commits that are not merged into “{branch}” and may be lost.",
                    &[("name", name), ("branch", &into)],
                )
            } else {
                gettext_f(
                    "“{name}” will be permanently deleted. It has commits that are not merged into HEAD and may be lost.",
                    &[("name", name)],
                )
            };
            (gettext("Delete Branch?"), body, None)
        }
        RefType::Tag => (
            gettext("Delete Tag?"),
            gettext_f("“{name}” will be permanently deleted.", &[("name", name)]),
            None,
        ),
        RefType::Stash => {
            // Resolve the stash now and delete it by SHA, so the right entry
            // is dropped even if the stash indices change meanwhile.
            let stash = git::get_stash_list(&path)
                .ok()
                .and_then(|stashes| stashes.into_iter().find(|s| s.name == name));
            let Some(stash) = stash else {
                ui.show_toast(&gettext("The stash no longer exists"));
                repo::refresh_repo(ui, state, APP_NAME);
                return;
            };
            (
                gettext("Delete Stash?"),
                gettext_f(
                    "“{message}” ({name}) will be permanently deleted. Its changes cannot be recovered.",
                    &[("message", &stash.message), ("name", name)],
                ),
                Some(stash.sha),
            )
        }
        RefType::Remote => return,
    };

    let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
    dialog.add_responses(&[
        ("cancel", &gettext("Cancel")),
        ("delete", &gettext("Delete")),
    ]);
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");

    let ui = ui.clone();
    let state = state.clone();
    let name = name.to_string();
    dialog.connect_response(Some("delete"), move |_, _| {
        let is_viewed = match &stash_sha {
            Some(sha) => ui
                .repo_view
                .commit_list
                .stash_head()
                .is_some_and(|(_, viewed_sha)| &viewed_sha == sha),
            None => {
                state.current_ref.borrow().as_deref() == Some(name.as_str())
                    && *state.current_ref_type.borrow() == Some(ref_type)
            }
        };

        // Find the neighbouring tag or stash now, while the deleted one still
        // marks its place in the list.
        let neighbor = if is_viewed {
            neighbor_ref(&path, ref_type, &name, stash_sha.as_deref())
        } else {
            None
        };

        let result = match (ref_type, &stash_sha) {
            (RefType::Branch, _) => git::delete_branch(&path, &name),
            (RefType::Tag, _) => git::delete_tag(&path, &name),
            (RefType::Stash, Some(sha)) => git::delete_stash(&path, sha),
            _ => return,
        };
        match result {
            Ok(()) => {
                if is_viewed {
                    // The viewed ref is gone; show its neighbour in the list,
                    // or else the default branch, rather than letting a
                    // refresh report it (and the selection) missing.
                    let next_ref = neighbor.and_then(|neighbor| match neighbor {
                        Neighbor::Tag(name) => Some(name),
                        // Dropping a stash renumbers the ones after it.
                        Neighbor::Stash(sha) => git::get_stash_list(&path)
                            .ok()?
                            .into_iter()
                            .find(|s| s.sha == sha)
                            .map(|s| s.name),
                    });
                    repo::load_repo(&ui, &state, APP_NAME, path.clone(), next_ref);
                } else {
                    repo::refresh_repo(&ui, &state, APP_NAME);
                }
                let args = [("name", name.as_str())];
                ui.show_toast(&match ref_type {
                    RefType::Branch | RefType::Remote => {
                        gettext_f("Deleted branch “{name}”", &args)
                    }
                    RefType::Tag => gettext_f("Deleted tag “{name}”", &args),
                    RefType::Stash => gettext("Deleted stash"),
                });
            }
            Err(e) => {
                let args = [("error", e.message())];
                ui.show_toast(&match ref_type {
                    RefType::Branch | RefType::Remote => {
                        gettext_f("Couldn't delete branch: {error}", &args)
                    }
                    RefType::Tag => gettext_f("Couldn't delete tag: {error}", &args),
                    RefType::Stash => gettext_f("Couldn't delete stash: {error}", &args),
                });
            }
        }
    });

    dialog.present(Some(window));
}

/// A tag or stash to show in place of one being deleted. Stashes are held by
/// SHA because their `stash@{N}` names shift when one is dropped.
enum Neighbor {
    Tag(String),
    Stash(String),
}

/// The tag or stash listed after `name` in the ref panel (or before it,
/// when it is last), or `None` if it is the only one or a branch.
fn neighbor_ref(
    path: &std::path::Path,
    ref_type: RefType,
    name: &str,
    stash_sha: Option<&str>,
) -> Option<Neighbor> {
    match ref_type {
        RefType::Tag => {
            let tags = sort_tags(&git::get_tag_list(path).ok()?);
            let index = tags.iter().position(|t| t.name == name)?;
            adjacent(&tags, index).map(|t| Neighbor::Tag(t.name.clone()))
        }
        RefType::Stash => {
            let stashes = git::get_stash_list(path).ok()?;
            let index = stashes
                .iter()
                .position(|s| Some(s.sha.as_str()) == stash_sha)?;
            adjacent(&stashes, index).map(|s| Neighbor::Stash(s.sha.clone()))
        }
        RefType::Branch | RefType::Remote => None,
    }
}

/// The item after `index`, or the one before it when `index` is last.
fn adjacent<T>(items: &[T], index: usize) -> Option<&T> {
    items
        .get(index + 1)
        .or_else(|| index.checked_sub(1).and_then(|i| items.get(i)))
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_prefers_the_next_item() {
        assert_eq!(adjacent(&["a", "b", "c"], 0), Some(&"b"));
        assert_eq!(adjacent(&["a", "b", "c"], 1), Some(&"c"));
    }

    #[test]
    fn adjacent_falls_back_to_the_previous_item_when_last() {
        assert_eq!(adjacent(&["a", "b", "c"], 2), Some(&"b"));
    }

    #[test]
    fn adjacent_is_none_for_a_lone_item() {
        assert_eq!(adjacent(&["a"], 0), None);
    }
}
