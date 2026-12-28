use gtk::{
    gdk,
    glib::{self},
    prelude::*,
};

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::i18n::gettext;
use crate::ui::{CommitList, CommitPagingState, DiffFileTree, RefPanel, copy_on_hover};

/// Minimum app width at which the changed-files column is shown beside the diff.
const FILE_TREE_MIN_APP_WIDTH: f64 = 1400.0;
/// Minimum width the changed-files column can be resized down to.
const FILE_TREE_MIN_WIDTH: i32 = 180;

#[derive(Clone)]
pub struct RepoView {
    /// Root widget containing the entire repository view (search + panels + diff).
    /// A breakpoint bin so the layout can adapt to the app width.
    pub widget: adw::BreakpointBin,

    // Search UI
    pub search_bar: gtk::SearchBar,
    pub search_entry: gtk::SearchEntry,
    pub search_spinner: adw::Spinner,
    pub search_status_label: gtk::Label,

    // Panels
    pub ref_panel: RefPanel,
    pub commit_list: CommitList,
    pub commit_paging_state: Rc<RefCell<CommitPagingState>>,

    // Diff UI
    pub diff_files_box: gtk::Box,
    pub diff_scrolled_window: gtk::ScrolledWindow,
    /// Changed-files sidebar, shown to the left of the diff on wide windows.
    pub diff_file_tree: DiffFileTree,
    /// Header row holding the author avatar, commit title and metadata subtitle.
    /// Hidden while the diff placeholder is shown.
    pub diff_header: gtk::Box,
    /// Container for the commit message + "Show more" toggle. Hidden while the
    /// diff placeholder is shown.
    pub commit_message_container: gtk::Box,
    /// Circular avatar showing the author's initials.
    pub diff_avatar_label: gtk::Label,
    /// Bold commit subject (first line of the commit message).
    pub commit_title_label: gtk::Label,
    /// Metadata subtitle: author name and email plus authored/committed dates.
    pub diff_metadata_label: gtk::Label,
    pub diff_sha_row: gtk::Box,
    pub diff_sha_label: gtk::Label,
    pub diff_sha_copy_text: Rc<RefCell<String>>,
    pub diff_expand_all_button: gtk::Button,
    pub diff_collapse_all_button: gtk::Button,
    pub commit_message_label: gtk::Label,
    /// Scrolls the commit message when "Show more" reveals a body taller than
    /// the reserved viewport, so the diff list below stays reachable.
    pub commit_message_scrolled: gtk::ScrolledWindow,
    pub expand_label: gtk::Label,
    pub full_message: Rc<RefCell<String>>,
    pub is_expanded: Rc<RefCell<bool>>,

    // Layout widgets (persistence reads/writes these positions)
    pub main_content_paned: gtk::Paned,
    pub horizontal_paned: gtk::Paned,
    /// Split between the changed-files column and the diff.
    pub diff_body_paned: gtk::Paned,
    /// Paned child wrapping the changed-files column; visible only when the
    /// window is wide enough and the column is enabled.
    file_tree_column: gtk::Box,
    /// Whether the app is currently at least `FILE_TREE_MIN_APP_WIDTH` wide.
    file_tree_fits: Rc<Cell<bool>>,
    /// Whether the user has the changed-files column turned on.
    file_tree_enabled: Rc<Cell<bool>>,
}

impl RepoView {
    /// Reset the diff panel to its empty state.
    ///
    /// Clears all diff file widgets, resets metadata labels, and disables the
    /// expand/collapse toggle. If `placeholder` is provided, a centered
    /// placeholder (icon + text) is shown in the cleared diff area.
    pub fn reset_diff(&self, placeholder: Option<&str>) {
        // Removing or hiding a focused widget would hand keyboard focus to an
        // unrelated widget (or none), e.g. when a refresh reloads the diff
        // being read. Keep it in the diff pane instead.
        self.diff_file_tree
            .clear_keeping_focus(&self.diff_scrolled_window);
        let focus_in_diff = [
            self.diff_files_box.upcast_ref::<gtk::Widget>(),
            self.diff_header.upcast_ref(),
            self.commit_message_container.upcast_ref(),
        ]
        .iter()
        .any(|w| crate::ui::focus::contains_focus(*w));
        if focus_in_diff {
            self.diff_scrolled_window.grab_focus();
        }
        while let Some(child) = self.diff_files_box.first_child() {
            self.diff_files_box.remove(&child);
        }
        if let Some(text) = placeholder {
            self.diff_files_box
                .append(&crate::ui::placeholder::centered(
                    crate::ui::placeholder::ICON_INFO,
                    text,
                ));
        }

        // Hide the diff header + commit message so the placeholder fills the
        // whole diff view; they're shown again when an actual diff loads.
        self.set_diff_chrome_visible(false);

        self.commit_title_label.set_text(&gettext("Commit Diff"));
        self.diff_metadata_label.set_text("");
        self.diff_avatar_label.set_text("");
        self.diff_sha_row.set_visible(false);
        self.commit_message_label.set_text("");
        self.expand_label.set_visible(false);
        *self.full_message.borrow_mut() = String::new();
        self.reset_commit_message_expansion();
        self.diff_expand_all_button.set_sensitive(false);
        self.diff_collapse_all_button.set_sensitive(false);
    }

    /// Show or hide the diff "chrome" (the header row with the metadata label
    /// and expand/collapse buttons, plus the commit message area).
    ///
    /// This is hidden while the empty/placeholder state is shown so the
    /// placeholder occupies the entire diff view, and shown again once a real
    /// diff is being displayed.
    pub fn set_diff_chrome_visible(&self, visible: bool) {
        self.diff_header.set_visible(visible);
        self.commit_message_container.set_visible(visible);
        self.diff_file_tree.widget.set_visible(visible);
    }

    /// Turn the changed-files column on or off. Even when on, it is only shown
    /// while the window is wide enough to fit it.
    pub fn set_file_tree_enabled(&self, enabled: bool) {
        self.file_tree_enabled.set(enabled);
        self.file_tree_column
            .set_visible(enabled && self.file_tree_fits.get());
    }

    /// Collapse the commit message back to its truncated height and reset scroll.
    pub fn reset_commit_message_expansion(&self) {
        *self.is_expanded.borrow_mut() = false;
        uncap_message_scroller(&self.commit_message_scrolled);
    }

    /// Builds the full repo screen (search bar + branch/commit panels + diff view).
    ///
    /// The `window` is only used for a couple of UX touches (entry width sizing).
    pub fn new(window: &gtk::ApplicationWindow) -> Self {
        // Search bar component
        let search_entry = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search messages, authors, or SHA"))
            .build();
        // adw::Spinner animates automatically whenever it is visible, so loading
        // state is controlled purely via `set_visible`. It expands to fill its
        // allocation, so constrain it to a small size. It is shown in the status
        // area (next to the match count) while a search is running.
        let search_spinner = adw::Spinner::builder()
            .visible(false)
            .width_request(16)
            .height_request(16)
            .build();
        search_spinner.set_valign(gtk::Align::Center);
        search_spinner.set_can_target(false);

        // Fixed width so showing/hiding results doesn't shift the centered search entry.
        let search_status_label = gtk::Label::builder().label("").build();
        search_status_label.set_width_chars(20);
        search_status_label.set_xalign(0.0);

        let search_container = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .halign(gtk::Align::Center)
            .build();

        search_entry.set_hexpand(false);
        search_entry.set_halign(gtk::Align::Center);

        // Keep entry width at 60% of window width
        let search_entry_for_update = search_entry.clone();
        let update_entry_width = move |win: &gtk::ApplicationWindow| {
            let (width, _) = win.default_size();
            let target_width = (width as f64 * 0.6) as i32;
            search_entry_for_update.set_width_request(target_width);
        };

        update_entry_width(window);
        let search_entry_for_resize = search_entry.clone();
        window.connect_default_width_notify(move |win| {
            let (width, _) = win.default_size();
            let target_width = (width as f64 * 0.6) as i32;
            search_entry_for_resize.set_width_request(target_width);
        });

        // Status area to the right of the entry: a spinner shown while a search
        // runs, followed by the match-count label once results are in.
        //
        // The spinner lives in a fixed-size slot so toggling its visibility does
        // not change the layout width. Otherwise the centered search entry would
        // shift/resize each time a (usually fast) search starts and finishes.
        let search_spinner_slot = gtk::Box::builder()
            .width_request(16)
            .height_request(16)
            .valign(gtk::Align::Center)
            .build();
        search_spinner_slot.append(&search_spinner);

        let search_status_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Center)
            .spacing(6)
            .margin_start(6)
            .build();
        search_status_box.append(&search_spinner_slot);
        search_status_box.append(&search_status_label);

        search_container.append(&search_entry);
        search_container.append(&search_status_box);

        let search_bar = gtk::SearchBar::builder().search_mode_enabled(false).build();
        search_bar.set_child(Some(&search_container));

        // ESC closes search bar while entry has focus
        let search_bar_for_esc = search_bar.clone();
        let search_key_controller = gtk::EventControllerKey::new();
        search_key_controller.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Escape {
                search_bar_for_esc.set_search_mode(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        search_entry.add_controller(search_key_controller);

        // Panels
        let commit_list = CommitList::new();
        let commit_paging_state = commit_list.paging_state();

        let ref_panel = RefPanel::new(&[]);
        let side_panel = ref_panel.widget.clone();

        // Diff UI
        let diff_files_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .vexpand(true)
            .build();

        // Initial empty state
        diff_files_box.append(&crate::ui::placeholder::centered(
            crate::ui::placeholder::ICON_INFO,
            &gettext("Select a commit to view diff"),
        ));

        let diff_scrolled_window = gtk::ScrolledWindow::builder()
            .min_content_height(200)
            .build();
        // Wrap in an explicit Viewport with scroll-to-focus disabled. Otherwise, when a
        // user clicks inside a per-file SourceView (which can be taller than the visible
        // diff area), the auto-created Viewport would scroll to bring the focused
        // SourceView into view, yanking the click position off-screen and making it
        // hard to click/select text in long diffs.
        // Natural vscroll policy: image previews can shrink to a minimum height of
        // 0, so the default (minimum) policy would collapse them in long diffs.
        let diff_viewport = gtk::Viewport::builder()
            .scroll_to_focus(false)
            .vscroll_policy(gtk::ScrollablePolicy::Natural)
            .child(&diff_files_box)
            .build();
        diff_scrolled_window.set_child(Some(&diff_viewport));
        diff_scrolled_window.set_vexpand(true);
        diff_scrolled_window.set_hexpand(true);

        // Circular avatar showing the author's initials (e.g. "MD").
        let diff_avatar_label = gtk::Label::builder()
            .label("")
            .width_request(36)
            .height_request(36)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .build();
        diff_avatar_label.add_css_class("commit-avatar");

        // Bold commit subject (first line of the commit message).
        let commit_title_label = gtk::Label::builder()
            .label(gettext("Commit Diff"))
            .halign(gtk::Align::Start)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .build();
        commit_title_label.add_css_class("commit-title");

        // Metadata subtitle: author name <email> + authored/committed dates.
        // Wrap so a long subtitle can't force the diff pane (and with it the
        // commit list columns) wider than the available space.
        let diff_metadata_label = gtk::Label::builder()
            .label("")
            .halign(gtk::Align::Start)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .natural_wrap_mode(gtk::NaturalWrapMode::None)
            .selectable(true)
            .build();
        diff_metadata_label.set_xalign(0.0);
        diff_metadata_label.add_css_class("dim-label");

        // Commit SHA, shown inline right after the authored/committed dates.
        let diff_sha_copy_row = copy_on_hover::CopyOnHoverRow::new(
            "",
            String::new(),
            &gettext("Copy commit SHA"),
            "copy-filename-btn",
            None,
        );
        diff_sha_copy_row.reveal_on_hover(&diff_sha_copy_row.widget);
        diff_sha_copy_row.copy_on_click();
        diff_sha_copy_row.label.add_css_class("dim-label");
        let diff_sha_row = diff_sha_copy_row.widget.clone();
        let diff_sha_label = diff_sha_copy_row.label.clone();
        let diff_sha_copy_text = diff_sha_copy_row.copy_text.clone();
        diff_sha_row.set_visible(false);

        // Subtitle row: dates on the left, SHA immediately after.
        let commit_subtitle_row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::Start)
            .build();
        commit_subtitle_row.append(&diff_metadata_label);
        commit_subtitle_row.append(&diff_sha_row);

        let commit_header_text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .valign(gtk::Align::Start)
            .hexpand(true)
            .build();
        commit_header_text.append(&commit_title_label);
        commit_header_text.append(&commit_subtitle_row);

        // Expand/collapse controls, floated to the top-right of the metadata so
        // the title/subtitle text can use the full width and flow around them.
        let diff_expand_all_button = gtk::Button::builder()
            .label(gettext("Expand all"))
            .tooltip_text(gettext("Expand all file diffs"))
            .build();
        diff_expand_all_button.add_css_class("flat");
        diff_expand_all_button.add_css_class("commit-control-button");
        diff_expand_all_button.set_sensitive(false);

        let diff_collapse_all_button = gtk::Button::builder()
            .label(gettext("Collapse all"))
            .tooltip_text(gettext("Collapse all file diffs"))
            .build();
        diff_collapse_all_button.add_css_class("flat");
        diff_collapse_all_button.add_css_class("commit-control-button");
        diff_collapse_all_button.set_sensitive(false);

        let diff_controls = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .build();
        diff_controls.add_css_class("commit-controls");
        diff_controls.append(&diff_expand_all_button);
        diff_controls.append(&diff_collapse_all_button);

        // Overlay the controls on top of the metadata text at the top-right.
        let diff_header_overlay = gtk::Overlay::builder().hexpand(true).build();
        diff_header_overlay.set_child(Some(&commit_header_text));
        diff_header_overlay.add_overlay(&diff_controls);

        // Diff header: avatar on the left, title + subtitle (with the controls
        // floated at the top-right) on the right.
        let diff_header = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .margin_start(10)
            .margin_end(10)
            .margin_top(10)
            .margin_bottom(5)
            .spacing(12)
            // Hidden initially; the diff view starts on the placeholder state.
            .visible(false)
            .build();
        diff_header.append(&diff_avatar_label);
        diff_header.append(&diff_header_overlay);

        let commit_message_container = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(10)
            .margin_end(10)
            .margin_bottom(5)
            // Hidden initially; the diff view starts on the placeholder state.
            .visible(false)
            .build();

        // Fill the pane so wrap uses allocated width, not the label's natural size.
        let commit_message_label = gtk::Label::builder()
            .label("")
            .halign(gtk::Align::Fill)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .natural_wrap_mode(gtk::NaturalWrapMode::None)
            .selectable(true)
            .xalign(0.0)
            .build();

        // Cap the expanded message with its own scroller so a huge body cannot
        // push the diff list off-screen. The "Show more"/"Show less" toggle
        // stays outside this scroller so it remains clickable.
        let commit_message_scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .vexpand(false)
            .hexpand(true)
            .has_frame(false)
            .build();
        // Clicking the selectable label should not yank the viewport to the
        // top of a message that is taller than the reserved area.
        let commit_message_viewport = gtk::Viewport::builder()
            .scroll_to_focus(false)
            .child(&commit_message_label)
            .build();
        commit_message_scrolled.set_child(Some(&commit_message_viewport));

        let expand_label = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .margin_top(5)
            .visible(false)
            .use_markup(true)
            .build();
        set_expand_label(&expand_label, false);
        expand_label.set_cursor_from_name(Some("pointer"));

        commit_message_container.append(&commit_message_scrolled);
        commit_message_container.append(&expand_label);

        let full_message = Rc::new(RefCell::new(String::new()));
        let is_expanded = Rc::new(RefCell::new(false));

        let diff_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .vexpand(true)
            .build();
        diff_box.append(&diff_header);
        diff_box.append(&commit_message_container);

        // Changed-files column to the left of the diff. Hidden by default and
        // only shown by the width breakpoint below, if the user has it enabled.
        let diff_file_tree = DiffFileTree::new();
        diff_file_tree.widget.set_visible(false);
        let file_tree_column = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .width_request(FILE_TREE_MIN_WIDTH)
            .visible(false)
            .build();
        diff_file_tree.widget.set_hexpand(true);
        file_tree_column.append(&diff_file_tree.widget);

        // Resizable split between the changed-files column and the diff. When
        // the column is hidden the paned hides its handle and the diff fills it.
        let diff_body_paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .vexpand(true)
            .start_child(&file_tree_column)
            .end_child(&diff_scrolled_window)
            .resize_start_child(false)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(true)
            .build();
        diff_box.append(&diff_body_paned);

        // Page Up/Down and Home/End scroll the diff while keyboard focus is
        // anywhere in the diff pane. Some widgets would use those keys for
        // themselves: the per-file text views (without scrolling the diff),
        // the changed-files list (moving its selection away from the file
        // just jumped to) and the selectable header labels (moving their text
        // cursor). Those hand the keys over in the capture phase, before
        // their own key bindings run. For the rest of the pane this is only a
        // fallback, so a long expanded commit message still scrolls itself.
        for widget in [
            diff_scrolled_window.upcast_ref::<gtk::Widget>(),
            diff_file_tree.widget.upcast_ref(),
            diff_header.upcast_ref(),
        ] {
            widget.add_controller(diff_scroll_key_controller(
                &diff_scrolled_window,
                gtk::PropagationPhase::Capture,
            ));
        }
        diff_box.add_controller(diff_scroll_key_controller(
            &diff_scrolled_window,
            gtk::PropagationPhase::Bubble,
        ));
        diff_box.add_controller(diff_focus_click_gesture(&diff_scrolled_window));
        // The expand/collapse buttons are disabled once used, which would
        // drop keyboard focus from the window altogether. Hand it to the diff
        // instead, so it can be paged through right away.
        for button in [&diff_expand_all_button, &diff_collapse_all_button] {
            let diff_scrolled_window = diff_scrolled_window.downgrade();
            button.connect_clicked(move |_| {
                if let Some(diff_scrolled_window) = diff_scrolled_window.upgrade() {
                    diff_scrolled_window.grab_focus();
                }
            });
        }

        let gesture = gtk::GestureClick::new();
        gesture.set_button(1);

        let commit_message_label_for_toggle = commit_message_label.clone();
        let expand_label_for_toggle = expand_label.clone();
        let full_message_for_toggle = full_message.clone();
        let is_expanded_for_toggle = is_expanded.clone();
        let scrolled_for_toggle = commit_message_scrolled.clone();
        let diff_box_for_toggle = diff_box.clone();
        gesture.connect_pressed(move |_, _, _, _| {
            let mut expanded = is_expanded_for_toggle.borrow_mut();
            *expanded = !*expanded;

            let full_msg = full_message_for_toggle.borrow();
            if *expanded {
                commit_message_label_for_toggle.set_text(&full_msg);
                set_expand_label(&expand_label_for_toggle, true);
                cap_expanded_message_scroller(&scrolled_for_toggle, diff_box_for_toggle.height());
                scrolled_for_toggle.vadjustment().set_value(0.0);
            } else {
                let lines: Vec<&str> = full_msg.lines().collect();
                let has_more = lines.len() > 5;
                let truncated = if has_more {
                    lines[..5].join("\n")
                } else {
                    full_msg.clone()
                };
                commit_message_label_for_toggle.set_text(&truncated);
                expand_label_for_toggle.set_visible(has_more);
                if has_more {
                    set_expand_label(&expand_label_for_toggle, false);
                }
                uncap_message_scroller(&scrolled_for_toggle);
            }
        });
        expand_label.add_controller(gesture);

        // Layout (paned widgets)
        let main_content_paned = gtk::Paned::new(gtk::Orientation::Vertical);
        main_content_paned.set_start_child(Some(&commit_list.widget));
        main_content_paned.set_end_child(Some(&diff_box));
        main_content_paned.set_resize_start_child(true);
        main_content_paned.set_resize_end_child(true);
        main_content_paned.set_shrink_start_child(true);
        main_content_paned.set_shrink_end_child(true);

        let recap_expanded_message = {
            let scrolled = commit_message_scrolled.clone();
            let is_expanded = is_expanded.clone();
            let diff_box = diff_box.clone();
            Rc::new(move || {
                if *is_expanded.borrow() {
                    cap_expanded_message_scroller(&scrolled, diff_box.height());
                }
            })
        };
        let recap_for_paned = recap_expanded_message.clone();
        main_content_paned.connect_notify_local(Some("position"), move |_, _| {
            recap_for_paned();
        });
        window.connect_default_height_notify(move |_| {
            recap_expanded_message();
        });

        let horizontal_paned = gtk::Paned::new(gtk::Orientation::Horizontal);
        horizontal_paned.set_start_child(Some(&side_panel));
        horizontal_paned.set_end_child(Some(&main_content_paned));
        horizontal_paned.set_resize_start_child(false);
        horizontal_paned.set_resize_end_child(true);
        horizontal_paned.set_shrink_start_child(true);
        horizontal_paned.set_shrink_end_child(true);

        // Main view: search bar + paned layout
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        content.append(&search_bar);
        content.append(&horizontal_paned);

        // The repo view fills the window, so its width is the app width.
        // BreakpointBin requires an explicit minimum size.
        let widget = adw::BreakpointBin::builder()
            .width_request(360)
            .height_request(300)
            .child(&content)
            .build();
        let wide_breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MinWidth,
            FILE_TREE_MIN_APP_WIDTH,
            adw::LengthUnit::Px,
        ));
        let file_tree_fits = Rc::new(Cell::new(false));
        let file_tree_enabled = Rc::new(Cell::new(true));
        {
            let column = file_tree_column.clone();
            let fits = file_tree_fits.clone();
            let enabled = file_tree_enabled.clone();
            wide_breakpoint.connect_apply(move |_| {
                fits.set(true);
                column.set_visible(enabled.get());
            });
        }
        {
            let column = file_tree_column.clone();
            let fits = file_tree_fits.clone();
            wide_breakpoint.connect_unapply(move |_| {
                fits.set(false);
                column.set_visible(false);
            });
        }
        adw::prelude::BreakpointBinExt::add_breakpoint(&widget, wide_breakpoint);

        Self {
            widget,
            search_bar,
            search_entry,
            search_spinner,
            search_status_label,
            ref_panel,
            commit_list,
            commit_paging_state,
            diff_files_box,
            diff_scrolled_window,
            diff_file_tree,
            diff_header,
            commit_message_container,
            diff_avatar_label,
            commit_title_label,
            diff_metadata_label,
            diff_sha_row,
            diff_sha_label,
            diff_sha_copy_text,
            diff_expand_all_button,
            diff_collapse_all_button,
            commit_message_label,
            commit_message_scrolled,
            expand_label,
            full_message,
            is_expanded,
            main_content_paned,
            horizontal_paned,
            diff_body_paned,
            file_tree_column,
            file_tree_fits,
            file_tree_enabled,
        }
    }
}

/// Minimum space reserved for the diff list when a long commit message is expanded.
const MIN_DIFF_SPACE: i32 = 160;
/// Floor for the expanded commit-message viewport so a short panel still scrolls.
const MIN_MESSAGE_VIEW: i32 = 80;

fn expanded_message_max_height(panel_height: i32) -> i32 {
    (panel_height / 2)
        .min(panel_height.saturating_sub(MIN_DIFF_SPACE))
        .max(MIN_MESSAGE_VIEW)
}

fn cap_expanded_message_scroller(scrolled: &gtk::ScrolledWindow, panel_height: i32) {
    let max_h = expanded_message_max_height(panel_height);
    if scrolled.max_content_height() != max_h {
        scrolled.set_max_content_height(max_h);
    }
}

fn uncap_message_scroller(scrolled: &gtk::ScrolledWindow) {
    if scrolled.max_content_height() != -1 {
        scrolled.set_max_content_height(-1);
    }
    scrolled.vadjustment().set_value(0.0);
}

/// Modifiers that turn the diff scroll keys into a different shortcut, e.g.
/// Ctrl+Page Down scrolls a file's diff sideways.
const SCROLL_KEY_MODIFIERS: gdk::ModifierType = gdk::ModifierType::SHIFT_MASK
    .union(gdk::ModifierType::CONTROL_MASK)
    .union(gdk::ModifierType::ALT_MASK)
    .union(gdk::ModifierType::SUPER_MASK)
    .union(gdk::ModifierType::HYPER_MASK)
    .union(gdk::ModifierType::META_MASK);

/// The diff scroll requested by a key press: a page for a plain Page Up/Down,
/// the top or bottom for a plain Home/End.
fn diff_scroll_for_key(keyval: gdk::Key, state: gdk::ModifierType) -> Option<gtk::ScrollType> {
    if state.intersects(SCROLL_KEY_MODIFIERS) {
        return None;
    }
    match keyval {
        gdk::Key::Page_Up | gdk::Key::KP_Page_Up => Some(gtk::ScrollType::PageBackward),
        gdk::Key::Page_Down | gdk::Key::KP_Page_Down => Some(gtk::ScrollType::PageForward),
        gdk::Key::Home | gdk::Key::KP_Home => Some(gtk::ScrollType::Start),
        gdk::Key::End | gdk::Key::KP_End => Some(gtk::ScrollType::End),
        _ => None,
    }
}

/// Key controller that scrolls the diff on Page Up/Down and Home/End.
fn diff_scroll_key_controller(
    diff_scrolled_window: &gtk::ScrolledWindow,
    phase: gtk::PropagationPhase,
) -> gtk::EventControllerKey {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(phase);
    let diff_scrolled_window = diff_scrolled_window.downgrade();
    controller.connect_key_pressed(move |_, keyval, _, state| {
        let Some(scroll) = diff_scroll_for_key(keyval, state) else {
            return glib::Propagation::Proceed;
        };
        if let Some(diff_scrolled_window) = diff_scrolled_window.upgrade() {
            // The scrolled window's own key binding action, so scrolling
            // looks the same as in every other scrolled area.
            diff_scrolled_window.emit_scroll_child(scroll, false);
        }
        glib::Propagation::Stop
    });
    controller
}

/// Click gesture for the diff pane that moves keyboard focus into the pane.
///
/// Most of the pane takes no focus when clicked (line numbers, image previews,
/// empty space). Focus would then stay in the commit list, where Page Up/Down
/// change the selected commit instead of scrolling the diff the user clicked.
fn diff_focus_click_gesture(diff_scrolled_window: &gtk::ScrolledWindow) -> gtk::GestureClick {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gdk::BUTTON_PRIMARY);
    // Capture phase: widgets that handle the click stop it from bubbling up.
    // Those that take focus themselves still do so afterwards.
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let diff_scrolled_window = diff_scrolled_window.downgrade();
    gesture.connect_pressed(move |gesture, _, _, _| {
        let Some(pane) = gesture.widget() else {
            return;
        };
        let focus_in_pane = pane
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| focus.is_ancestor(&pane));
        if focus_in_pane {
            return;
        }
        if let Some(diff_scrolled_window) = diff_scrolled_window.upgrade() {
            diff_scrolled_window.grab_focus();
        }
    });
    gesture
}

/// Label the link that expands or collapses a long commit message.
pub fn set_expand_label(label: &gtk::Label, expanded: bool) {
    let text = if expanded {
        gettext("Show less")
    } else {
        gettext("Show more")
    };
    label.set_markup(&format!("<b>{}</b>", glib::markup_escape_text(&text)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_message_max_height_caps_at_half_panel() {
        assert_eq!(expanded_message_max_height(800), 400);
        assert_eq!(expanded_message_max_height(400), 200);
    }

    #[test]
    fn expanded_message_max_height_leaves_diff_space_on_short_panels() {
        assert_eq!(expanded_message_max_height(200), MIN_MESSAGE_VIEW);
        assert_eq!(expanded_message_max_height(0), MIN_MESSAGE_VIEW);
    }

    /// Asserts that each key, pressed with `state`, requests `expected`.
    fn assert_scroll(
        keys: &[gdk::Key],
        state: gdk::ModifierType,
        expected: Option<gtk::ScrollType>,
    ) {
        for key in keys {
            assert_eq!(diff_scroll_for_key(*key, state), expected, "{key:?}");
        }
    }

    #[test]
    fn page_keys_scroll_by_a_page() {
        let plain = gdk::ModifierType::empty();
        assert_scroll(
            &[gdk::Key::Page_Up, gdk::Key::KP_Page_Up],
            plain,
            Some(gtk::ScrollType::PageBackward),
        );
        assert_scroll(
            &[gdk::Key::Page_Down, gdk::Key::KP_Page_Down],
            plain,
            Some(gtk::ScrollType::PageForward),
        );
    }

    #[test]
    fn home_and_end_scroll_to_the_top_and_bottom() {
        let plain = gdk::ModifierType::empty();
        assert_scroll(
            &[gdk::Key::Home, gdk::Key::KP_Home],
            plain,
            Some(gtk::ScrollType::Start),
        );
        assert_scroll(
            &[gdk::Key::End, gdk::Key::KP_End],
            plain,
            Some(gtk::ScrollType::End),
        );
    }

    #[test]
    fn scroll_keys_ignore_lock_and_pointer_button_state() {
        let state = gdk::ModifierType::LOCK_MASK | gdk::ModifierType::BUTTON1_MASK;
        assert_scroll(
            &[gdk::Key::Page_Down],
            state,
            Some(gtk::ScrollType::PageForward),
        );
        assert_scroll(&[gdk::Key::End], state, Some(gtk::ScrollType::End));
    }

    #[test]
    fn scroll_keys_with_modifiers_are_left_alone() {
        let keys = [
            gdk::Key::Page_Up,
            gdk::Key::Page_Down,
            gdk::Key::Home,
            gdk::Key::End,
        ];
        for modifier in [
            gdk::ModifierType::CONTROL_MASK,
            gdk::ModifierType::SHIFT_MASK,
            gdk::ModifierType::ALT_MASK,
            gdk::ModifierType::SUPER_MASK,
        ] {
            assert_scroll(&keys, modifier, None);
        }
    }

    #[test]
    fn other_keys_do_not_scroll_the_diff() {
        let keys = [gdk::Key::Down, gdk::Key::space, gdk::Key::Return];
        assert_scroll(&keys, gdk::ModifierType::empty(), None);
    }
}
