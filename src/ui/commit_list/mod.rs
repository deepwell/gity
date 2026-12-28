//! Commit list UI component for displaying git commits with infinite scroll.
//!
//! This module provides the `CommitList` widget which displays a paginated,
//! scrollable list of git commits with columns for message, author, SHA, and date.

use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::{Ref, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use crate::git::{self, GitCommit, NewRefKind};
use crate::i18n::gettext;
use crate::logger::Logger;
use crate::ui::copy_on_hover::{copy_text_to_clipboard, is_copy_shortcut};
use crate::ui::{Entry, GridCell, focus};

/// Number of commits to load per page during infinite scroll.
const COMMIT_PAGE_SIZE: usize = 200;

/// Maximum number of pages to auto-load while searching for a pending
/// selection SHA (e.g. after a refresh). At `COMMIT_PAGE_SIZE` per page,
/// this caps the search to roughly 50 * 200 = 10,000 commits before we
/// fall back to selecting the first commit.
const MAX_PENDING_SELECT_PAGES: u32 = 50;

// =============================================================================
// Public types
// =============================================================================

/// Messages sent from UI to the background commit loading worker.
#[derive(Debug)]
pub enum CommitLoadRequest {
    /// Request the next page of commits.
    NextPage,
    /// Stop the worker thread.
    Stop,
}

/// State tracking for paginated commit loading.
#[derive(Default)]
pub struct CommitPagingState {
    /// Current generation ID (incremented on each new load to invalidate stale results).
    pub generation: u64,
    /// Whether a page load is currently in progress.
    pub is_loading: bool,
    /// Whether all commits have been loaded.
    pub done: bool,
    /// Channel to send requests to the worker thread.
    pub request_tx: Option<mpsc::Sender<CommitLoadRequest>>,
    /// Source ID for the polling timeout (for cleanup).
    pub result_source: Option<glib::SourceId>,
    /// Optional performance logging for first page load.
    pub pending_first_page_log: Option<(Instant, PathBuf, String)>,
    /// SHA of a commit to select once it appears in the loaded commits.
    /// Used to preserve the user's selection across a refresh; pages are
    /// auto-loaded (without waiting for scroll) until the SHA is found,
    /// the worker reports done, or the auto-load cap is reached.
    pub pending_select_sha: Option<String>,
    /// Number of pages auto-loaded so far while searching for
    /// `pending_select_sha`. Bounded by `MAX_PENDING_SELECT_PAGES`.
    pub pending_select_pages_loaded: u32,
    /// Called when `pending_select_sha` could not be found and the first
    /// commit was selected instead.
    pub on_pending_select_missing: Option<Box<dyn Fn()>>,
    /// Whether the first page of commits has been added to the store.
    pub first_page_loaded: bool,
    /// Result of the uncommitted-changes check, which runs alongside the
    /// commit pages: `None` until it reports, then whether the row is shown.
    pub worktree_row: Option<bool>,
    /// Holds keyboard focus while a reload that started with focus in the
    /// list is in flight (the list itself, while its rows are gone). Once the
    /// selection is restored, focus moves to the selected row, unless it has
    /// moved off this widget in the meantime.
    focus_keeper: Option<glib::WeakRef<gtk::Widget>>,
}

/// A scrollable list widget displaying git commits with infinite scroll support.
///
/// The widget displays commits in a column view with:
/// - Commit message (with optional tag chips)
/// - Author name
/// - SHA (abbreviated)
/// - Date
///
/// Commits are loaded on-demand as the user scrolls, with pages loaded
/// in a background thread to keep the UI responsive.
#[derive(Clone)]
pub struct CommitList {
    /// The root scrolled window widget.
    pub widget: gtk::ScrolledWindow,
    /// Selection model for commit selection (supports shift-click range select).
    pub selection_model: gtk::MultiSelection,
    /// The underlying data store.
    pub store: gio::ListStore,
    /// Shared paging state.
    paging_state: Rc<RefCell<CommitPagingState>>,
    /// Generation counter for invalidating stale loads.
    generation_counter: Arc<AtomicU64>,
    /// Tag mapping: commit SHA -> list of tag names.
    tags: Rc<RefCell<HashMap<String, Vec<String>>>>,
    /// Upstream branch for current ref: (ref_name, commit_sha) to show a chip on that commit.
    upstream: Rc<RefCell<Option<(String, String)>>>,
    /// Primary branch head: (branch_name, commit_sha) to show a chip when viewing another branch.
    branch_head: Rc<RefCell<Option<(String, String)>>>,
    /// Viewed stash: (stash_name, commit_sha) to show a chip on the stash commit.
    stash_head: Rc<RefCell<Option<(String, String)>>>,
    /// Rows whose message cell is bound, so their chips can be updated in place.
    bound_message_cells: BoundCells,
    /// Handler for "New Branch…"/"New Tag…" in a commit's context menu (set
    /// via `on_create_ref`).
    create_ref_handler: CreateRefHandler,
}

/// The list items whose message cell is currently bound.
type BoundCells = Rc<RefCell<Vec<gtk::ListItem>>>;

/// The registered create handler, shared with the context menu's actions.
type CreateRefHandler = Rc<RefCell<Option<Rc<dyn Fn(NewRefKind, String)>>>>;

/// Called when a commit row is right-clicked, with the commit's SHA, the
/// clicked cell, and the click position in the cell's coordinates.
type ContextClickHandler = Rc<dyn Fn(&str, &gtk::Widget, f64, f64)>;

impl CommitList {
    /// Create a new CommitList widget.
    pub fn new() -> Self {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection_model = gtk::MultiSelection::new(Some(store.clone()));
        let column_view = gtk::ColumnView::new(Some(selection_model.clone()));

        let tags: Rc<RefCell<HashMap<String, Vec<String>>>> = Rc::new(RefCell::new(HashMap::new()));
        let upstream: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let branch_head: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let stash_head: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let bound_message_cells: BoundCells = Rc::new(RefCell::new(Vec::new()));
        let create_ref_handler: CreateRefHandler = Rc::new(RefCell::new(None));
        let on_context_click = install_context_menu(&column_view, &create_ref_handler);

        // Create column factories
        let message_column = create_message_column_with_tags(
            &gettext("Message"),
            600,
            tags.clone(),
            upstream.clone(),
            branch_head.clone(),
            stash_head.clone(),
            bound_message_cells.clone(),
            on_context_click.clone(),
        );
        let author_column = create_column(
            &gettext("Author"),
            150,
            false,
            on_context_click.clone(),
            |c: &GitCommit| c.author.clone(),
        );
        let sha_column = create_column(
            &gettext("SHA"),
            120,
            false,
            on_context_click.clone(),
            |c: &GitCommit| {
                if c.is_worktree() {
                    String::new()
                } else {
                    short_sha(&c.id)
                }
            },
        );
        let date_column = create_column(
            &gettext("Date"),
            200,
            false,
            on_context_click,
            |c: &GitCommit| c.date.clone(),
        );

        column_view.append_column(&message_column);
        column_view.append_column(&author_column);
        column_view.append_column(&sha_column);
        column_view.append_column(&date_column);
        install_copy_shortcut(&column_view, &store, &bound_message_cells);

        let scrolled_window = gtk::ScrolledWindow::builder().build();
        scrolled_window.set_child(Some(&column_view));
        scrolled_window.set_vexpand(true);
        scrolled_window.set_hexpand(true);

        let paging_state = Rc::new(RefCell::new(CommitPagingState::default()));
        let generation_counter = Arc::new(AtomicU64::new(0));

        // Infinite scroll: request the next page when nearing the bottom.
        setup_infinite_scroll(&scrolled_window, &paging_state);

        Self {
            widget: scrolled_window,
            selection_model,
            store,
            paging_state,
            generation_counter,
            tags,
            upstream,
            branch_head,
            stash_head,
            bound_message_cells,
            create_ref_handler,
        }
    }

    /// Register the handler for "New Branch…" and "New Tag…" in a commit's
    /// context menu. It is called with the kind of ref to create and the SHA
    /// of the right-clicked commit.
    pub fn on_create_ref<F: Fn(NewRefKind, String) + 'static>(&self, callback: F) {
        *self.create_ref_handler.borrow_mut() = Some(Rc::new(callback));
    }

    /// Load commits from a repository branch.
    ///
    /// # Arguments
    /// * `path` - Path to the git repository
    /// * `branch_ref` - Branch reference to load commits from
    /// * `initial_selection_sha` - Optional SHA to select once it appears in
    ///   the loaded commits (used to preserve selection across a refresh).
    ///   If `None`, the first commit is auto-selected on first page.
    /// * `on_selection_missing` - Called if `initial_selection_sha` is not
    ///   found and the first commit is selected instead
    /// * `on_first_page_branch` - Callback invoked with the branch name when the first page loads
    pub fn load_commits(
        &self,
        path: PathBuf,
        branch_ref: String,
        initial_selection_sha: Option<String>,
        on_selection_missing: Option<Box<dyn Fn()>>,
        on_first_page_branch: impl Fn(String) + 'static,
    ) {
        let on_first_page_branch: Rc<dyn Fn(String)> = Rc::new(on_first_page_branch);
        start_commit_paging(
            &self.widget,
            &self.store,
            &self.selection_model,
            &self.paging_state,
            &self.generation_counter,
            path,
            branch_ref,
            initial_selection_sha,
            on_selection_missing,
            on_first_page_branch,
        );
    }

    /// Get a clone of the paging state for external access.
    pub fn paging_state(&self) -> Rc<RefCell<CommitPagingState>> {
        self.paging_state.clone()
    }

    /// Set the tags for commits. This updates the tag display in the message column.
    ///
    /// # Arguments
    /// * `new_tags` - HashMap mapping commit SHA to list of tag names
    pub fn set_tags(&self, new_tags: HashMap<String, Vec<String>>) {
        *self.tags.borrow_mut() = new_tags;
        self.refresh_chips();
    }

    /// Set the upstream branch for the current ref. When set, a chip is shown on the commit
    /// where the upstream points. Pass `None` to hide the upstream chip.
    pub fn set_upstream(&self, upstream: Option<(String, String)>) {
        *self.upstream.borrow_mut() = upstream;
        self.refresh_chips();
    }

    /// Set the primary branch head. When set, a chip (e.g. "main") is shown on the commit
    /// where that branch currently points. Pass `None` to hide the chip.
    pub fn set_branch_head(&self, branch_head: Option<(String, String)>) {
        *self.branch_head.borrow_mut() = branch_head;
        self.refresh_chips();
    }

    /// Set the viewed stash. When set, a chip (e.g. "stash@{0}") is shown on the
    /// stash commit. Pass `None` to hide the chip.
    pub fn set_stash_head(&self, stash_head: Option<(String, String)>) {
        *self.stash_head.borrow_mut() = stash_head;
        self.refresh_chips();
    }

    /// Update the chips of the rows on screen. Tags can arrive after the
    /// commits, so this must not disturb the selection or scroll position,
    /// as signalling every row as changed would.
    fn refresh_chips(&self) {
        let cells = self.bound_message_cells.borrow().clone();
        for cell in &cells {
            bind_message_cell(
                cell,
                &self.tags,
                &self.upstream,
                &self.branch_head,
                &self.stash_head,
            );
        }
    }

    /// The viewed stash as (stash_name, commit_sha), if a stash is shown.
    pub fn stash_head(&self) -> Option<(String, String)> {
        self.stash_head.borrow().clone()
    }

    /// Return indices of all selected commits in list order.
    pub fn selected_indices(&self) -> Vec<u32> {
        let bitset = self.selection_model.selection();
        let n = self.store.n_items();
        (0..n).filter(|&i| bitset.contains(i)).collect()
    }

    /// Return the SHA of the first (newest) selected commit, if any. This is
    /// `git::WORKTREE_ID` when the "Uncommitted changes" row is selected.
    pub fn selected_commit_sha(&self) -> Option<String> {
        let indices = self.selected_indices();
        indices
            .first()
            .and_then(|&idx| commit_sha_at(&self.store, idx))
    }

    /// Return (oldest_sha, newest_sha, count) when multiple commits are selected.
    pub fn selected_commit_range(&self) -> Option<(String, String, usize)> {
        let indices = self.selected_indices();
        if indices.len() <= 1 {
            return None;
        }
        let min_idx = *indices.iter().min().unwrap();
        let max_idx = *indices.iter().max().unwrap();
        let newest_sha = commit_sha_at(&self.store, min_idx)?;
        let oldest_sha = commit_sha_at(&self.store, max_idx)?;
        Some((oldest_sha, newest_sha, indices.len()))
    }

    /// Clear all commits and stop any in-flight loading.
    pub fn clear(&self) {
        // Invalidate any in-flight paging generation and stop the worker.
        let generation = self.generation_counter.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut st = self.paging_state.borrow_mut();
            st.generation = generation;
            if let Some(tx) = st.request_tx.take() {
                let _ = tx.send(CommitLoadRequest::Stop);
            }
            if let Some(source) = st.result_source.take() {
                source.remove();
            }
            st.is_loading = false;
            st.done = true;
            st.pending_first_page_log = None;
            st.pending_select_sha = None;
            st.pending_select_pages_loaded = 0;
            st.on_pending_select_missing = None;
            st.first_page_loaded = false;
            st.worktree_row = None;
            st.focus_keeper = None;
        }

        // Clear tags, upstream, branch head, and stash head.
        self.tags.borrow_mut().clear();
        *self.upstream.borrow_mut() = None;
        *self.branch_head.borrow_mut() = None;
        *self.stash_head.borrow_mut() = None;

        // Clear UI list + selection.
        self.store.remove_all();
        self.selection_model.unselect_all();
    }
}

impl Default for CommitList {
    fn default() -> Self {
        Self::new()
    }
}

// =============================================================================
// Private types
// =============================================================================

/// Messages sent from the background worker to the UI.
#[derive(Debug)]
enum CommitLoadResponse {
    /// A page of commits was loaded successfully.
    Page {
        generation: u64,
        branch_name: String,
        commits: Vec<GitCommit>,
        done: bool,
        is_first_page: bool,
    },
    /// The uncommitted-changes check finished. May arrive before or after
    /// the first page.
    WorktreeRow { generation: u64, show: bool },
    /// An error occurred while loading commits.
    Error { generation: u64, message: String },
}

// =============================================================================
// Private helper functions
// =============================================================================

/// Number of rows in `store` above the first commit: 1 while the
/// "Uncommitted changes" row is shown, else 0. Add it to a revwalk index
/// (e.g. a search match) to get that commit's row.
pub fn row_offset(store: &gio::ListStore) -> u32 {
    let is_worktree = store
        .item(0)
        .and_downcast::<glib::BoxedAnyObject>()
        .is_some_and(|obj| obj.borrow::<GitCommit>().is_worktree());
    u32::from(is_worktree)
}

/// The row to select by default: the newest commit, leaving any uncommitted
/// row a click away, or the uncommitted row when there are no commits.
/// `None` if the list is empty.
fn default_row(store: &gio::ListStore) -> Option<u32> {
    let last = store.n_items().checked_sub(1)?;
    Some(row_offset(store).min(last))
}

/// Number of leading characters shown for an abbreviated commit SHA.
const SHORT_SHA_LEN: usize = 7;

/// Abbreviate a full commit SHA to its short form (first 7 characters).
/// SHAs are ASCII hex, so slicing on a char count is byte-safe.
fn short_sha(id: &str) -> String {
    id.chars().take(SHORT_SHA_LEN).collect()
}

/// Create a column for the commit list view.
fn create_column<F>(
    title: &str,
    width: i32,
    expand: bool,
    on_context_click: ContextClickHandler,
    extractor: F,
) -> gtk::ColumnViewColumn
where
    F: Fn(&GitCommit) -> String + 'static + Clone,
{
    let factory = gtk::SignalListItemFactory::new();

    factory.connect_setup(move |_factory, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = GridCell::default();
        attach_context_click(row.upcast_ref(), item, &on_context_click);
        item.set_child(Some(&row));
    });

    let extractor_for_bind = extractor.clone();
    factory.connect_bind(move |_factory, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let child = item.child().and_downcast::<GridCell>().unwrap();
        let entry_obj = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let commit: Ref<GitCommit> = entry_obj.borrow();
        let ent = Entry {
            name: extractor_for_bind(&commit),
        };
        child.set_entry(&ent);
    });

    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_resizable(true);
    column.set_fixed_width(width);
    if expand {
        column.set_expand(true);
    }
    column
}

/// Install the commit context menu on `column_view` and return the handler
/// that shows it for a right-clicked cell. The menu's actions act on the
/// commit that was last right-clicked.
fn install_context_menu(
    column_view: &gtk::ColumnView,
    create_ref_handler: &CreateRefHandler,
) -> ContextClickHandler {
    let context_sha: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    let action_group = gio::SimpleActionGroup::new();
    for (name, kind) in [
        ("new-branch", NewRefKind::Branch),
        ("new-tag", NewRefKind::Tag),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let create_ref_handler = create_ref_handler.clone();
        let context_sha = context_sha.clone();
        action.connect_activate(move |_, _| {
            let sha = context_sha.borrow_mut().take();
            // Clone out of the cell so the handler may re-register itself.
            let handler = create_ref_handler.borrow().clone();
            if let (Some(sha), Some(handler)) = (sha, handler) {
                handler(kind, sha);
            }
        });
        action_group.add_action(&action);
    }
    column_view.insert_action_group("commit", Some(&action_group));

    let menu = gio::Menu::new();
    menu.append(Some(&gettext("New Branch…")), Some("commit.new-branch"));
    menu.append(Some(&gettext("New Tag…")), Some("commit.new-tag"));
    // One popover for all rows; cells are recycled as the list scrolls, so
    // none of them can own it.
    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_parent(column_view);
    popover.set_has_arrow(true);

    let column_view = column_view.clone();
    Rc::new(move |sha, cell, x, y| {
        let Some(point) =
            cell.compute_point(&column_view, &gtk::graphene::Point::new(x as f32, y as f32))
        else {
            return;
        };
        *context_sha.borrow_mut() = Some(sha.to_string());
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
            point.x() as i32,
            point.y() as i32,
            1,
            1,
        )));
        popover.popup();
    })
}

/// Make Ctrl+C on a focused commit row copy the commit's full SHA. Nothing is
/// copied for the "Uncommitted changes" row.
fn install_copy_shortcut(
    column_view: &gtk::ColumnView,
    store: &gio::ListStore,
    bound_message_cells: &BoundCells,
) {
    // Weak: the column view owns this controller.
    let column_view_ref = column_view.downgrade();
    let store = store.downgrade();
    let bound_message_cells = Rc::downgrade(bound_message_cells);
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if !is_copy_shortcut(key, modifiers) {
            return glib::Propagation::Proceed;
        }
        let sha = column_view_ref
            .upgrade()
            .zip(store.upgrade())
            .zip(bound_message_cells.upgrade())
            .and_then(|((column_view, store), cells)| {
                let position = focused_row_position(&column_view, &cells.borrow())?;
                commit_sha_at(&store, position)
            })
            .filter(|sha| sha != git::WORKTREE_ID);
        match sha {
            Some(sha) => {
                copy_text_to_clipboard(&sha);
                glib::Propagation::Stop
            }
            None => glib::Propagation::Proceed,
        }
    });
    column_view.add_controller(keys);
}

/// The position of the commit row that has keyboard focus, if any. GTK keeps
/// the row widgets private, so this finds the bound message cell inside the
/// window's focus widget (the row) or holding it (a cell).
fn focused_row_position(
    column_view: &gtk::ColumnView,
    bound_message_cells: &[gtk::ListItem],
) -> Option<u32> {
    let focus = column_view.root()?.focus()?;
    if !focus.is_ancestor(column_view) {
        return None;
    }
    bound_message_cells
        .iter()
        .find(|item| {
            item.child().is_some_and(|cell| {
                cell == focus || cell.is_ancestor(&focus) || focus.is_ancestor(&cell)
            })
        })
        .map(|item| item.position())
        .filter(|&position| position != gtk::INVALID_LIST_POSITION)
}

/// Report right-clicks on `cell` to `on_context_click` with the SHA of the
/// commit currently bound to `item`.
fn attach_context_click(
    cell: &gtk::Widget,
    item: &gtk::ListItem,
    on_context_click: &ContextClickHandler,
) {
    let right_click = gtk::GestureClick::new();
    right_click.set_button(3);
    // Weak: the item owns the cell, which owns this gesture.
    let item = item.downgrade();
    let on_context_click = on_context_click.clone();
    right_click.connect_pressed(move |gesture, _, x, y| {
        let Some(entry_obj) = item
            .upgrade()
            .and_then(|item| item.item())
            .and_downcast::<glib::BoxedAnyObject>()
        else {
            return;
        };
        let commit = entry_obj.borrow::<GitCommit>();
        // Branches and tags can't point at uncommitted changes.
        if commit.is_worktree() {
            return;
        }
        let sha = commit.id.clone();
        drop(commit);
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(cell) = gesture.widget() {
            on_context_click(&sha, &cell, x, y);
        }
    });
    cell.add_controller(right_click);
}

/// Maximum number of pre-allocated tag chips per row.
/// Most commits have 0-2 tags; 5 should cover edge cases.
const MAX_TAG_CHIPS: usize = 5;

/// Create a pre-allocated tag chip label widget (hidden by default).
fn create_tag_chip() -> gtk::Label {
    let chip = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    chip.add_css_class("tag-chip");
    chip.set_widget_name("tag-chip");
    chip
}

/// Create a pre-allocated branch head chip label (hidden by default).
fn create_branch_chip() -> gtk::Label {
    let chip = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    chip.add_css_class("branch-chip");
    chip.set_widget_name("branch-chip");
    chip
}

/// Create a pre-allocated upstream chip label (hidden by default).
fn create_upstream_chip() -> gtk::Label {
    let chip = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    chip.add_css_class("upstream-chip");
    chip.set_widget_name("upstream-chip");
    chip
}

/// Create a pre-allocated stash chip label (hidden by default).
fn create_stash_chip() -> gtk::Label {
    let chip = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    chip.add_css_class("stash-chip");
    chip.set_widget_name("stash-chip");
    chip
}

/// Create the message column with branch head, upstream, stash, and tag chip support.
/// Chips are pre-allocated during setup to avoid GTK state tracking issues.
#[allow(clippy::too_many_arguments)]
fn create_message_column_with_tags(
    title: &str,
    width: i32,
    tags: Rc<RefCell<HashMap<String, Vec<String>>>>,
    upstream: Rc<RefCell<Option<(String, String)>>>,
    branch_head: Rc<RefCell<Option<(String, String)>>>,
    stash_head: Rc<RefCell<Option<(String, String)>>>,
    bound_cells: BoundCells,
    on_context_click: ContextClickHandler,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();

    factory.connect_setup(move |_factory, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let container = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .build();

        // Branch head chip (e.g. "main"), shown when viewing a different branch
        let branch_chip = create_branch_chip();
        container.append(&branch_chip);

        // Upstream chip (one per row, shown when commit is upstream HEAD)
        let upstream_chip = create_upstream_chip();
        container.append(&upstream_chip);

        // Stash chip (shown on the stash commit when viewing a stash)
        let stash_chip = create_stash_chip();
        container.append(&stash_chip);

        // Pre-allocate tag chip labels (hidden by default)
        for _ in 0..MAX_TAG_CHIPS {
            let chip = create_tag_chip();
            container.append(&chip);
        }

        // Message inscription (using gtk::Inscription for performance)
        let message_label = gtk::Inscription::builder()
            .xalign(0.0)
            .hexpand(true)
            .build();
        message_label.set_widget_name("commit-message");

        container.append(&message_label);
        attach_context_click(container.upcast_ref(), item, &on_context_click);
        item.set_child(Some(&container));
    });

    let bound_for_bind = bound_cells.clone();
    factory.connect_bind(move |_factory, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        bind_message_cell(item, &tags, &upstream, &branch_head, &stash_head);
        let mut bound = bound_for_bind.borrow_mut();
        if !bound.contains(item) {
            bound.push(item.clone());
        }
    });

    factory.connect_unbind(move |_factory, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        bound_cells.borrow_mut().retain(|bound| bound != item);
        if let Some(container) = item.child().and_downcast::<gtk::Box>() {
            let mut child = container.first_child();
            while let Some(widget) = child {
                let name = widget.widget_name();
                if name == "branch-chip"
                    || name == "upstream-chip"
                    || name == "stash-chip"
                    || name == "tag-chip"
                {
                    widget.set_visible(false);
                }
                child = widget.next_sibling();
            }
        }
    });

    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_resizable(true);
    column.set_fixed_width(width);
    column.set_expand(true);
    column
}

/// Fill a message cell: its chips and the message's first line.
fn bind_message_cell(
    item: &gtk::ListItem,
    tags: &RefCell<HashMap<String, Vec<String>>>,
    upstream: &RefCell<Option<(String, String)>>,
    branch_head: &RefCell<Option<(String, String)>>,
    stash_head: &RefCell<Option<(String, String)>>,
) {
    let container = item.child().and_downcast::<gtk::Box>().unwrap();
    let entry_obj = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
    let commit: Ref<GitCommit> = entry_obj.borrow();

    let tags_map = tags.borrow();
    let commit_tags = tags_map.get(&commit.id);
    let upstream_opt = upstream.borrow().clone();
    let branch_head_opt = branch_head.borrow().clone();
    let stash_head_opt = stash_head.borrow().clone();

    let mut chip_index = 0;
    let mut child = container.first_child();
    while let Some(widget) = child {
        if widget.widget_name() == "branch-chip" {
            if let Some(chip) = widget.downcast_ref::<gtk::Label>() {
                if let Some((ref name, ref sha)) = branch_head_opt {
                    if commit.id == *sha {
                        chip.set_label(name);
                        chip.set_visible(true);
                    } else {
                        chip.set_visible(false);
                    }
                } else {
                    chip.set_visible(false);
                }
            }
        } else if widget.widget_name() == "upstream-chip" {
            if let Some(chip) = widget.downcast_ref::<gtk::Label>() {
                if let Some((ref_name, sha)) = upstream_opt.as_ref() {
                    if commit.id == *sha {
                        chip.set_label(ref_name);
                        chip.set_visible(true);
                    } else {
                        chip.set_visible(false);
                    }
                } else {
                    chip.set_visible(false);
                }
            }
        } else if widget.widget_name() == "stash-chip" {
            if let Some(chip) = widget.downcast_ref::<gtk::Label>() {
                match stash_head_opt.as_ref() {
                    Some((name, sha)) if commit.id == *sha => {
                        chip.set_label(name);
                        chip.set_visible(true);
                    }
                    _ => chip.set_visible(false),
                }
            }
        } else if widget.widget_name() == "tag-chip" {
            if let Some(chip) = widget.downcast_ref::<gtk::Label>() {
                if let Some(tags) = commit_tags {
                    if chip_index < tags.len() {
                        chip.set_label(&tags[chip_index]);
                        chip.set_visible(true);
                    } else {
                        chip.set_visible(false);
                    }
                } else {
                    chip.set_visible(false);
                }
                chip_index += 1;
            }
        } else if widget.widget_name() == "commit-message" {
            // Set the message text
            if let Some(label) = widget.downcast_ref::<gtk::Inscription>() {
                let first_line = commit.message.lines().next().unwrap_or("").trim();
                label.set_text(Some(first_line));
                if commit.is_worktree() {
                    label.add_css_class("uncommitted-changes");
                } else {
                    label.remove_css_class("uncommitted-changes");
                }
            }
        }
        child = widget.next_sibling();
    }
}

/// Set up infinite scroll behavior on the scrolled window.
fn setup_infinite_scroll(
    scrolled_window: &gtk::ScrolledWindow,
    paging_state: &Rc<std::cell::RefCell<CommitPagingState>>,
) {
    let paging_state_for_scroll = paging_state.clone();
    scrolled_window
        .vadjustment()
        .connect_value_changed(move |adj| {
            let value = adj.value();
            let upper = adj.upper();
            let page_size = adj.page_size();

            // Nothing scrollable yet (or still laying out).
            if upper <= 0.0 || page_size <= 0.0 {
                return;
            }

            // Trigger when within ~half a page of the bottom.
            let near_bottom = value + page_size >= upper - (page_size * 0.5);
            if !near_bottom {
                return;
            }

            let mut st = paging_state_for_scroll.borrow_mut();
            if st.done || st.is_loading {
                return;
            }
            let Some(tx) = st.request_tx.clone() else {
                return;
            };
            st.is_loading = true;
            let _ = tx.send(CommitLoadRequest::NextPage);
        });
}

/// Find the index of a commit by SHA in the store. Returns `None` if not found.
fn commit_sha_at(store: &gio::ListStore, idx: u32) -> Option<String> {
    let item = store.item(idx)?;
    let boxed = item.downcast::<glib::BoxedAnyObject>().ok()?;
    let commit: Ref<GitCommit> = boxed.borrow();
    Some(commit.id.clone())
}

fn find_commit_index_by_sha(store: &gio::ListStore, sha: &str) -> Option<u32> {
    let n = store.n_items();
    for i in 0..n {
        let Some(obj) = store.item(i) else { continue };
        let Ok(boxed) = obj.downcast::<glib::BoxedAnyObject>() else {
            continue;
        };
        let commit: Ref<GitCommit> = boxed.borrow();
        if commit.id == sha {
            return Some(i);
        }
    }
    None
}

/// Removing the rows makes GTK move keyboard focus elsewhere in the window
/// (on its next layout) if one of them had it. Hold it on the list itself
/// instead, so the restored selection can take it back (see
/// `focus_restored_selection`). Call before the rows are removed.
fn keep_focus_during_reload(
    scrolled_window: &gtk::ScrolledWindow,
    paging_state: &Rc<RefCell<CommitPagingState>>,
    store: &gio::ListStore,
) {
    let had_focus = focus::contains_focus(scrolled_window);
    // A reload of a reload: focus is already held on the list.
    let keeper = paging_state.borrow_mut().focus_keeper.take();
    let keeping = keeper
        .and_then(|k| k.upgrade())
        .is_some_and(|k| focus::is_focus(&k));
    store.remove_all();
    if !(had_focus || keeping) {
        return;
    }
    let Some(column_view) = scrolled_window.child() else {
        return;
    };
    // With no rows to focus, the list takes focus itself.
    column_view.grab_focus();
    let focus = scrolled_window.root().and_then(|root| root.focus());
    paging_state.borrow_mut().focus_keeper = focus.map(|w| w.downgrade());
}

/// Once a reload has restored the selection, give keyboard focus back to the
/// list, on the selected row, if it held focus when the reload started.
fn focus_restored_selection(
    scrolled_window: &gtk::ScrolledWindow,
    selection_model: &gtk::MultiSelection,
    paging_state: &Rc<RefCell<CommitPagingState>>,
) {
    let mut st = paging_state.borrow_mut();
    if st.focus_keeper.is_none() || st.pending_select_sha.is_some() {
        return;
    }
    let selection = selection_model.selection();
    if selection.is_empty() {
        return;
    }
    let keeper = st.focus_keeper.take().and_then(|k| k.upgrade());
    drop(st);
    if !keeper.is_some_and(|k| focus::is_focus(&k)) {
        return;
    }
    if let Some(column_view) = scrolled_window.child().and_downcast::<gtk::ColumnView>() {
        // Moves focus itself only while the window is active; otherwise it
        // just sets the list's focus row, which grabbing focus then lands on.
        column_view.scroll_to(selection.minimum(), None, gtk::ListScrollFlags::FOCUS, None);
        column_view.grab_focus();
    }
}

/// Record the uncommitted-changes check result and, once the first page is
/// in, add the row above it. Before that, the first page adds it instead.
fn apply_worktree_row(
    scrolled_window: &gtk::ScrolledWindow,
    store: &gio::ListStore,
    selection_model: &gtk::MultiSelection,
    paging_state: &Rc<RefCell<CommitPagingState>>,
    show: bool,
) {
    let mut st = paging_state.borrow_mut();
    st.worktree_row = Some(show);
    if !st.first_page_loaded {
        return;
    }
    let restore_selection = st
        .pending_select_sha
        .as_deref()
        .is_some_and(git::is_worktree_id);
    if restore_selection {
        st.pending_select_sha = None;
        st.on_pending_select_missing = None;
    }
    drop(st);

    if show {
        let at_top = scrolled_window.vadjustment().value() <= 0.0;
        // The selection model shifts the existing selection down with it,
        // so this doesn't change what is selected or reload the diff.
        store.insert(
            0,
            &glib::BoxedAnyObject::new(GitCommit::worktree_placeholder()),
        );
        // The list keeps the previously first row in place, which would leave
        // the new row just above the viewport.
        let column_view = scrolled_window.child().and_downcast::<gtk::ColumnView>();
        if let Some(column_view) = column_view.filter(|_| at_top || restore_selection) {
            column_view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        }
    }
    // The newest row is the uncommitted one if shown, else the newest commit;
    // either way it is the best match for a selected uncommitted row. Without
    // any commits, the uncommitted row is the only one there is to select.
    let only_row = show && store.n_items() == 1;
    if (restore_selection || only_row) && store.n_items() > 0 {
        selection_model.select_item(0, true);
    }
}

/// Poll for commit page results from the background worker.
fn poll_commit_pages(
    rx: mpsc::Receiver<CommitLoadResponse>,
    expected_generation: u64,
    scrolled_window: gtk::ScrolledWindow,
    store: gio::ListStore,
    selection_model: gtk::MultiSelection,
    paging_state: Rc<std::cell::RefCell<CommitPagingState>>,
    on_first_page_branch: Rc<dyn Fn(String)>,
) {
    // Stop polling if a newer generation started.
    if paging_state.borrow().generation != expected_generation {
        return;
    }

    loop {
        match rx.try_recv() {
            Ok(CommitLoadResponse::Page {
                generation,
                branch_name,
                commits,
                done,
                is_first_page,
            }) => {
                if generation != expected_generation {
                    continue;
                }

                // The check may have finished first; then the row goes on top now.
                let worktree_row = paging_state.borrow().worktree_row;
                if is_first_page && worktree_row == Some(true) {
                    store.append(&glib::BoxedAnyObject::new(GitCommit::worktree_placeholder()));
                }
                for commit in commits {
                    store.append(&glib::BoxedAnyObject::new(GitCommit {
                        id: commit.id,
                        message: commit.message,
                        author: commit.author,
                        date: commit.date,
                    }));
                }

                {
                    let mut st = paging_state.borrow_mut();
                    st.is_loading = false;
                    st.done = done;
                    st.first_page_loaded = true;
                }

                // Try to honor any pending selection SHA before the default
                // "select first commit on first page" behavior. This is what
                // preserves the user's selected commit across a refresh.
                let mut had_pending_target = paging_state.borrow().pending_select_sha.is_some();
                let mut found_pending_target = false;
                let pending_sha = paging_state.borrow().pending_select_sha.clone();
                // A selected uncommitted row is restored by the
                // `WorktreeRow` handler if the check hasn't reported yet.
                let awaiting_worktree_row = pending_sha.as_deref().is_some_and(git::is_worktree_id)
                    && worktree_row.is_none();
                if let Some(sha) = pending_sha.filter(|_| !awaiting_worktree_row) {
                    // The uncommitted row is only ever first, and it goes away
                    // once the changes are committed or discarded: then fall
                    // back to the newest commit without reporting it missing.
                    if git::is_worktree_id(&sha) && worktree_row != Some(true) {
                        let mut st = paging_state.borrow_mut();
                        st.pending_select_sha = None;
                        st.on_pending_select_missing = None;
                        had_pending_target = false;
                    } else if let Some(idx) = find_commit_index_by_sha(&store, &sha) {
                        selection_model.select_item(idx, true);
                        crate::search::SearchHandler::scroll_to_item(
                            &scrolled_window,
                            &selection_model,
                            idx,
                        );
                        let mut st = paging_state.borrow_mut();
                        st.pending_select_sha = None;
                        st.on_pending_select_missing = None;
                        drop(st);
                        found_pending_target = true;
                    }
                }

                if is_first_page {
                    (on_first_page_branch)(branch_name);

                    // Only auto-select the newest commit when no target SHA
                    // was requested (or it was already found above).
                    if !had_pending_target && let Some(row) = default_row(&store) {
                        selection_model.select_item(row, true);
                    }

                    // Optional "open repo" perf log (first page only).
                    let pending_log = paging_state.borrow_mut().pending_first_page_log.take();
                    if let Some((started_at, repo_path, label)) = pending_log {
                        glib::idle_add_local_once(move || {
                            Logger::info(&format!(
                                "{}: {}ms ({})",
                                label,
                                started_at.elapsed().as_millis(),
                                repo_path.display()
                            ));
                        });
                    }
                }

                // If a target was pending and we still haven't found it,
                // either auto-load the next page or fall back to selecting
                // the first commit if we've exhausted our budget.
                if had_pending_target && !found_pending_target && !awaiting_worktree_row {
                    let mut st = paging_state.borrow_mut();
                    if st.pending_select_sha.is_some() {
                        st.pending_select_pages_loaded =
                            st.pending_select_pages_loaded.saturating_add(1);
                        let exhausted =
                            st.done || st.pending_select_pages_loaded >= MAX_PENDING_SELECT_PAGES;
                        if exhausted {
                            st.pending_select_sha = None;
                            let on_missing = st.on_pending_select_missing.take();
                            drop(st);
                            if selection_model.selection().is_empty()
                                && let Some(row) = default_row(&store)
                            {
                                selection_model.select_item(row, true);
                            }
                            if let Some(on_missing) = on_missing {
                                on_missing();
                            }
                        } else if !st.is_loading
                            && let Some(tx) = st.request_tx.clone()
                        {
                            st.is_loading = true;
                            let _ = tx.send(CommitLoadRequest::NextPage);
                        }
                    }
                }
                focus_restored_selection(&scrolled_window, &selection_model, &paging_state);
            }
            Ok(CommitLoadResponse::WorktreeRow { generation, show }) => {
                if generation != expected_generation {
                    continue;
                }
                apply_worktree_row(
                    &scrolled_window,
                    &store,
                    &selection_model,
                    &paging_state,
                    show,
                );
                focus_restored_selection(&scrolled_window, &selection_model, &paging_state);
            }
            Ok(CommitLoadResponse::Error {
                generation,
                message,
            }) => {
                if generation != expected_generation {
                    continue;
                }
                paging_state.borrow_mut().is_loading = false;
                Logger::error(&format!("Error loading commits: {}", message));
            }
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                paging_state.borrow_mut().is_loading = false;
                break;
            }
        }
    }

    if paging_state.borrow().generation != expected_generation {
        return;
    }

    // Schedule the next poll.
    let scrolled_window_clone = scrolled_window.clone();
    let store_clone = store.clone();
    let selection_model_clone = selection_model.clone();
    let paging_state_clone = paging_state.clone();
    let on_first_page_branch_clone = on_first_page_branch.clone();
    let source_id = glib::timeout_add_local_once(std::time::Duration::from_millis(30), move || {
        poll_commit_pages(
            rx,
            expected_generation,
            scrolled_window_clone,
            store_clone,
            selection_model_clone,
            paging_state_clone,
            on_first_page_branch_clone,
        );
    });
    paging_state.borrow_mut().result_source = Some(source_id);
}

/// Start the commit paging process for a repository.
#[allow(clippy::too_many_arguments)]
fn start_commit_paging(
    scrolled_window: &gtk::ScrolledWindow,
    store: &gio::ListStore,
    selection_model: &gtk::MultiSelection,
    paging_state: &Rc<std::cell::RefCell<CommitPagingState>>,
    generation_counter: &Arc<AtomicU64>,
    path: PathBuf,
    branch_ref: String,
    initial_selection_sha: Option<String>,
    on_selection_missing: Option<Box<dyn Fn()>>,
    on_first_page_branch: Rc<dyn Fn(String)>,
) {
    // Clear existing items + cancel any in-flight worker.
    keep_focus_during_reload(scrolled_window, paging_state, store);
    selection_model.unselect_all();
    {
        let mut st = paging_state.borrow_mut();
        if let Some(tx) = st.request_tx.take() {
            let _ = tx.send(CommitLoadRequest::Stop);
        }
        if let Some(source) = st.result_source.take() {
            source.remove();
        }
        st.is_loading = false;
        st.done = false;
        st.pending_select_sha = initial_selection_sha;
        st.pending_select_pages_loaded = 0;
        st.on_pending_select_missing = on_selection_missing;
        st.first_page_loaded = false;
        st.worktree_row = None;
    }

    // New generation for this load.
    let generation = generation_counter.fetch_add(1, Ordering::SeqCst) + 1;
    paging_state.borrow_mut().generation = generation;

    let (req_tx, req_rx) = mpsc::channel::<CommitLoadRequest>();
    let (res_tx, res_rx) = mpsc::channel::<CommitLoadResponse>();
    let expected_generation = generation;

    {
        let mut st = paging_state.borrow_mut();
        st.request_tx = Some(req_tx.clone());
        st.result_source = None;
    }

    // Start polling for commit pages on the main thread.
    poll_commit_pages(
        res_rx,
        expected_generation,
        scrolled_window.clone(),
        store.clone(),
        selection_model.clone(),
        paging_state.clone(),
        on_first_page_branch,
    );

    // Worker thread: create revwalk once, then emit pages when requested (scroll-driven).
    let path_for_thread = path.clone();
    let branch_for_thread = branch_ref.clone();
    let generation_counter_for_thread = generation_counter.clone();
    std::thread::spawn(move || {
        let commit_ref = branch_for_thread;
        let actual_branch_name = commit_ref.clone();

        // `git status` can take a while on a large working tree (~200 ms for
        // the Linux kernel). It runs on its own thread once the first page is
        // sent, so it neither holds back nor competes with that page, and the
        // row is added when it reports.
        let mut start_worktree_check = Some({
            let path = path_for_thread.clone();
            let commit_ref = commit_ref.clone();
            let res_tx = res_tx.clone();
            move || {
                std::thread::spawn(move || {
                    let show = git::ref_has_worktree_changes(&path, &commit_ref);
                    let _ = res_tx.send(CommitLoadResponse::WorktreeRow {
                        generation: expected_generation,
                        show,
                    });
                });
            }
        });

        let repo = match git2::Repository::open(&path_for_thread) {
            Ok(r) => r,
            Err(e) => {
                let _ = res_tx.send(CommitLoadResponse::Error {
                    generation: expected_generation,
                    message: e.to_string(),
                });
                return;
            }
        };

        let opts = git::CommitQueryOptions::for_branch(&commit_ref);
        let mut walker = match git::CommitWalker::new(&repo, opts) {
            Ok(w) => w,
            Err(e) => {
                let _ = res_tx.send(CommitLoadResponse::Error {
                    generation: expected_generation,
                    message: e.to_string(),
                });
                return;
            }
        };

        let mut is_first_page = true;
        while let Ok(CommitLoadRequest::NextPage) = req_rx.recv() {
            if generation_counter_for_thread.load(Ordering::Relaxed) != expected_generation {
                break;
            }

            let (commits, done) = match walker.next_page(COMMIT_PAGE_SIZE, None) {
                Ok(v) => v,
                Err(e) => {
                    let _ = res_tx.send(CommitLoadResponse::Error {
                        generation: expected_generation,
                        message: e.to_string(),
                    });
                    return;
                }
            };

            let _ = res_tx.send(CommitLoadResponse::Page {
                generation: expected_generation,
                branch_name: actual_branch_name.clone(),
                commits,
                done,
                is_first_page,
            });
            if let Some(start) = start_worktree_check.take() {
                start();
            }

            is_first_page = false;
            if done {
                break;
            }
        }
    });

    // Kick off first page immediately.
    paging_state.borrow_mut().is_loading = true;
    let _ = req_tx.send(CommitLoadRequest::NextPage);
}
