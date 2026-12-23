//! A1: what RumoMail tells assistive technology.
//!
//! GPUI builds an AccessKit tree per frame once a client (VoiceOver, an
//! accessibility inspector) has attached; the macOS adapter serves it as
//! `NSAccessibility`. These tests attach a simulated client to the test
//! window and read the tree the adapter would be given: roles, names,
//! selection, focus, and that an accessible action reaches the same code as
//! the mouse and the keyboard.
//!
//! Debug builds make GPUI panic on a duplicate node id while a client is
//! attached, so walking the app with a client attached (every test here)
//! also proves the ids of the views it visits are unique.

use support::hang_guard;
mod support;

use gpui::accesskit::{Action, Live, Node, NodeId, Role, TreeUpdate};
use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::ui::a11y;
use rumomail_app::ui::components::toast::{self, Toast};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use std::collections::HashMap;
use support::{focused_pane, keys, overlay, type_text};

/// One frame's accessibility tree, as the platform adapter receives it.
struct Tree {
    nodes: HashMap<NodeId, Node>,
    parents: HashMap<NodeId, NodeId>,
    order: Vec<NodeId>,
    focus: NodeId,
}

impl Tree {
    fn from(update: &TreeUpdate) -> Self {
        let mut parents = HashMap::new();
        for (id, node) in &update.nodes {
            for child in node.children() {
                parents.insert(*child, *id);
            }
        }
        Self {
            nodes: update.nodes.iter().cloned().collect(),
            parents,
            order: update.nodes.iter().map(|(id, _)| *id).collect(),
            focus: update.focus,
        }
    }

    fn name(node: &Node) -> String {
        node.label()
            .or_else(|| node.value())
            .unwrap_or_default()
            .to_owned()
    }

    fn all(&self, role: Role) -> Vec<(NodeId, &Node)> {
        self.order
            .iter()
            .filter_map(|id| self.nodes.get(id).map(|node| (*id, node)))
            .filter(|(_, node)| node.role() == role)
            .collect()
    }

    fn names(&self, role: Role) -> Vec<String> {
        self.all(role)
            .into_iter()
            .map(|(_, node)| Self::name(node))
            .collect()
    }

    /// The first node of `role` whose name contains `text`.
    fn find(&self, role: Role, text: &str) -> Option<(NodeId, &Node)> {
        self.all(role)
            .into_iter()
            .find(|(_, node)| Self::name(node).contains(text))
    }

    #[track_caller]
    fn expect(&self, role: Role, text: &str) -> (NodeId, &Node) {
        self.find(role, text).unwrap_or_else(|| {
            panic!(
                "no {role:?} named like {text:?}; the {role:?} nodes are {:#?}",
                self.names(role)
            )
        })
    }

    fn has(&self, role: Role, text: &str) -> bool {
        self.find(role, text).is_some()
    }

    /// Whether `ancestor` is above `id`.
    fn is_under(&self, mut id: NodeId, ancestor: NodeId) -> bool {
        while let Some(parent) = self.parents.get(&id) {
            if *parent == ancestor {
                return true;
            }
            id = *parent;
        }
        false
    }

    fn focused(&self) -> Option<&Node> {
        self.nodes.get(&self.focus)
    }

    fn focused_name(&self) -> String {
        self.focused().map(Self::name).unwrap_or_default()
    }

    /// Every piece of text in the tree, for "is this anywhere" checks.
    fn text(&self) -> String {
        self.order
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .map(|node| {
                format!(
                    "{}\n{}\n{}\n",
                    node.label().unwrap_or_default(),
                    node.value().unwrap_or_default(),
                    node.description().unwrap_or_default()
                )
            })
            .collect()
    }
}

/// Draw a frame and read the tree a connected client is given.
fn tree(cx: &mut VisualTestContext) -> Tree {
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        Tree::from(
            window
                .last_a11y_tree_update()
                .expect("a client is attached, so a tree was built"),
        )
    })
}

fn open(cx: &mut TestAppContext) -> (Entity<Shell>, &mut VisualTestContext) {
    hang_guard::arm();
    let (shell, _provider, cx) = support::open_shell(cx);
    // VoiceOver (or an inspector) connects.
    cx.simulate_accessibility_activation();
    (shell, cx)
}

/// `AXPress` on a node. The macOS adapter turns it into AccessKit's
/// `Click`, which GPUI delivers as a mouse press and release at the centre
/// of the node's frame (`Window::handle_a11y_action`; not callable from
/// outside GPUI). This does exactly that with the frame the tree reports,
/// so it also proves the frame is where the element is.
#[track_caller]
fn press(cx: &mut VisualTestContext, tree: &Tree, target: NodeId) {
    let node = &tree.nodes[&target];
    assert!(
        node.supports_action(Action::Click),
        "{:?} {:?} does not offer a press",
        node.role(),
        Tree::name(node)
    );
    let frame = node.bounds().expect("a pressable node has a frame");
    let scale = cx.update(|window, _| window.scale_factor()) as f64;
    let centre = gpui::point(
        gpui::px(((frame.x0 + frame.x1) / 2. / scale) as f32),
        gpui::px(((frame.y0 + frame.y1) / 2. / scale) as f32),
    );
    cx.simulate_click(centre, gpui::Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn nothing_is_built_until_a_client_attaches(cx: &mut TestAppContext) {
    hang_guard::arm();
    let (_shell, _provider, cx) = support::open_shell(cx);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(window.is_a11y_enabled());
        assert!(!window.is_a11y_active(), "no client: no tree work");
        assert!(window.last_a11y_tree_update().is_none());
    });
    cx.simulate_accessibility_activation();
    let tree = tree(cx);
    assert!(tree.nodes.len() > 20, "{} nodes", tree.nodes.len());
}

/// The node of role `role` named like `text` in a fresh frame.
#[track_caller]
fn node(cx: &mut VisualTestContext, role: Role, text: &str) -> (Tree, NodeId) {
    let tree = tree(cx);
    let (id, _) = tree.expect(role, text);
    (tree, id)
}

#[gpui::test]
fn the_window_is_a_sidebar_a_list_and_a_reader(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let tree = tree(cx);

    // Sidebar: a list box of accounts, mailboxes and labels with counts.
    let (sidebar, _) = tree.expect(Role::ListBox, "Mailboxes");
    let (inbox, inbox_node) = tree.expect(Role::ListBoxOption, "Inbox, ");
    assert!(tree.is_under(inbox, sidebar));
    assert!(Tree::name(inbox_node).ends_with("current view"));
    assert_eq!(inbox_node.is_selected(), Some(true));
    assert!(tree.has(Role::ListBoxOption, "All accounts, 3 accounts"));
    assert!(tree.has(Role::ListBoxOption, "Projects/Sync engine, label"));
    assert!(tree.has(Role::ListBoxOption, "Travel, shared label"));
    assert!(tree.has(Role::Heading, "Labels"));

    // Thread list: a list box named after the mailbox; one option per
    // conversation with state, people, subject, snippet and date.
    let (list, _) = tree.expect(Role::ListBox, "Inbox");
    let first = support::cursor_thread(&shell, cx);
    let (row, row_node) = tree.expect(Role::ListBoxOption, &first.subject);
    assert!(tree.is_under(row, list));
    let spoken = Tree::name(row_node);
    // A20: the name is state, sender and subject; the snippet is the
    // description (without a repeated subject), never the name.
    assert!(spoken.ends_with(&first.subject), "{spoken}");
    let description = row_node.description().unwrap_or_default().to_string();
    let snippet =
        rumomail_app::ui::thread_list::row::strip_leading_subject(&first.snippet, &first.subject);
    let head: String = snippet.chars().take(20).collect();
    assert!(description.contains(&head), "{description}");
    assert!(!spoken.contains(&head), "{spoken}");
    assert_eq!(spoken.starts_with("Unread, "), first.unread, "{spoken}");
    assert_eq!(spoken.contains("Starred, "), first.starred, "{spoken}");
    assert_eq!(row_node.position_in_set(), Some(0));
    let total = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len());
    assert_eq!(row_node.size_of_set(), Some(total));
    assert_eq!(row_node.is_selected(), Some(true));
    assert!(row_node.supports_action(Action::Click));
    let rows = tree
        .all(Role::ListBoxOption)
        .into_iter()
        .filter(|(id, _)| tree.is_under(*id, list))
        .count();
    assert!(rows >= 8 && rows < total, "only the rows on screen: {rows}");
    assert!(tree.has(Role::Heading, "Inbox"));
    assert!(tree.has(Role::Label, &format!("{total} conversations")));

    // The list has the keyboard, and its cursor row is what is reported
    // as focused, so a screen reader reads the conversation.
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert_eq!(tree.focus, row);

    // Chrome: no title bar of its own, its buttons sit in the panes'
    // top rows and the sidebar's foot (the palette is `cmd-k`).
    for name in [
        "Search mail",
        "Compose",
        "Hide sidebar",
        "Show assistant",
        "Settings",
    ] {
        assert!(tree.has(Role::Button, name), "no button {name}");
    }
    assert!(tree.has(Role::Status, "Up to date"));
    // The reader previews the cursor conversation without taking focus.
    let (reader, _) = tree.expect(Role::Document, &first.subject);
    assert_ne!(tree.focus, reader);

    // The sidebar button is one button, named for what a click does now.
    assert!(!tree.has(Role::Button, "Show sidebar"));
    cx.simulate_keystrokes("cmd-ctrl-s");
    let hidden = self::tree(cx);
    assert!(hidden.has(Role::Button, "Show sidebar"));
    assert!(!hidden.has(Role::Button, "Hide sidebar"));
}

/// A20: macOS reads `AXSelected` off a node only when it is item-like and
/// selectable. In accesskit_macos 0.27.3 (the version in Cargo.lock),
/// `isAccessibilitySelected` answers for item-like roles (`ListBoxOption`
/// is one) whose `selected` property is present at all and which are not
/// disabled; a `ListBox` maps to `AXList` and answers
/// `accessibilityRows` / `accessibilitySelectedRows`. So every row of the
/// sidebar, the thread list and the palette must carry `selected` (false
/// as well as true), sit in a list box, and exactly the cursor row says
/// true.
#[gpui::test]
fn every_row_of_the_sidebar_list_and_palette_is_selectable_for_macos(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let window_tree = tree(cx);
    for list_name in ["Mailboxes", "Inbox"] {
        let (list, _) = window_tree.expect(Role::ListBox, list_name);
        let rows: Vec<_> = window_tree
            .all(Role::ListBoxOption)
            .into_iter()
            .filter(|(id, _)| window_tree.is_under(*id, list))
            .collect();
        assert!(rows.len() > 3, "{list_name}: {} rows", rows.len());
        for (_, node) in &rows {
            assert!(
                node.is_selected().is_some(),
                "{list_name}: {:?} has no selected state",
                Tree::name(node)
            );
            assert!(!Tree::name(node).is_empty(), "{list_name}: a nameless row");
        }
        let selected: Vec<String> = rows
            .iter()
            .filter(|(_, node)| node.is_selected() == Some(true))
            .map(|(_, node)| Tree::name(node))
            .collect();
        if list_name == "Mailboxes" {
            // The current scope and the current view are both selected
            // (they are two independent choices), nothing else.
            assert_eq!(selected.len(), 2, "{selected:?}");
            assert!(
                selected.iter().any(|n| n.starts_with("All accounts")),
                "{selected:?}"
            );
            assert!(
                selected.iter().any(|n| n.starts_with("Inbox")),
                "{selected:?}"
            );
        } else {
            assert_eq!(selected.len(), 1, "{list_name}: {selected:?}");
        }
    }

    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    let palette = tree(cx);
    let (dialog, _) = palette.expect(Role::Dialog, "Command palette");
    let options: Vec<_> = palette
        .all(Role::ListBoxOption)
        .into_iter()
        .filter(|(id, _)| palette.is_under(*id, dialog))
        .collect();
    assert!(options.len() > 5);
    assert!(options.iter().all(|(_, node)| node.is_selected().is_some()));
    assert_eq!(
        options
            .iter()
            .filter(|(_, node)| node.is_selected() == Some(true))
            .count(),
        1
    );
    let (listbox, _) = palette
        .all(Role::ListBox)
        .into_iter()
        .find(|(id, _)| palette.is_under(*id, dialog))
        .expect("the results are a list box");
    assert!(options.iter().all(|(id, _)| palette.is_under(*id, listbox)));
    keys(cx, "escape");
}

#[gpui::test]
fn focus_follows_the_cursor_and_state_changes_are_mirrored(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let before = tree(cx);
    let first = before.focus;

    keys(cx, "j");
    let second_thread = support::cursor_thread(&shell, cx);
    let after = tree(cx);
    assert_ne!(after.focus, first, "the focused node moved with the cursor");
    assert!(
        after.focused_name().contains(&second_thread.subject),
        "{}",
        after.focused_name()
    );
    assert_eq!(after.focused().unwrap().position_in_set(), Some(1));
    assert_eq!(after.nodes[&first].is_selected(), Some(false));

    // Star it: the same node now says so.
    let starred = second_thread.starred;
    keys(cx, "s");
    let toggled = tree(cx);
    assert_eq!(toggled.focus, after.focus, "same row, same node");
    assert_eq!(
        toggled.focused_name().contains("Starred, "),
        !starred,
        "{}",
        toggled.focused_name()
    );

    // Checking rows (`x`) is spoken too, and the bulk bar says how many.
    keys(cx, "x");
    let checked = tree(cx);
    assert!(
        checked
            .all(Role::ListBoxOption)
            .iter()
            .any(|(_, node)| Tree::name(node).starts_with("Checked, ")),
        "a checked row says so"
    );
    assert!(checked.has(Role::Label, "1 selected"));
    assert!(checked.has(Role::Button, "Clear selection"));
    keys(cx, "escape");

    // The sidebar takes the keyboard: its cursor row is the focused node.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Sidebar, window, cx);
    });
    let sidebar = tree(cx);
    let (list, _) = sidebar.expect(Role::ListBox, "Mailboxes");
    assert!(sidebar.is_under(sidebar.focus, list));
    assert_eq!(sidebar.focused().unwrap().role(), Role::ListBoxOption);
    let at = sidebar.focused_name();
    keys(cx, "j");
    assert_ne!(tree(cx).focused_name(), at);
}

#[gpui::test]
fn the_reader_exposes_the_conversation_as_text(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let thread = support::cursor_thread(&shell, cx);
    keys(cx, "enter");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    let tree = tree(cx);

    // The pane is a document named after the conversation, and has focus.
    let (reader, _) = tree.expect(Role::Document, &thread.subject);
    assert_eq!(tree.focus, reader);
    let (subject, heading) = tree.expect(Role::Heading, &thread.subject);
    assert!(tree.is_under(subject, reader));
    assert_eq!(heading.level(), Some(1));
    assert!(tree.has(Role::Label, &format!("{} messages", thread.message_count)));

    // The newest message is open: a heading with who, to whom and when,
    // then its body as static text in reading order, links as links.
    let (_, message) = tree.expect(Role::Heading, "Maya Okafor <maya@northwind.example>, to ");
    assert_eq!(message.level(), Some(2));
    assert!(message.supports_action(Action::Click), "collapses on press");
    let (body, _) = tree.expect(Role::Label, "Done, hiring is now second.");
    assert!(tree.is_under(body, reader));
    // R3: a raw URL reads as its short label (host and path); the
    // description says where it really leads.
    let (link, link_node) = tree.expect(Role::Link, "docs.northwind.example/q3-planning");
    assert!(tree.is_under(link, reader));
    assert!(link_node.supports_action(Action::Click));
    let leads_to = link_node.description().unwrap_or_default().to_string();
    assert!(
        leads_to.contains("docs.northwind.example"),
        "where the link leads: {leads_to:?}"
    );
    // Earlier messages are collapsed buttons that say who and what.
    let (_, collapsed) = tree.expect(Role::Button, "Jonas Weber, ");
    assert!(Tree::name(collapsed).ends_with("collapsed message"));
    // Attachments and the actions.
    assert!(tree.has(Role::Button, "Attachment Q3-agenda.pdf"));
    assert!(tree.has(Role::Button, "Save Q3-agenda.pdf as"));
    let (toolbar, _) = tree.expect(Role::Toolbar, "Conversation actions");
    for name in [
        "Archive",
        "Move to Trash",
        "Reply",
        "Forward",
        "Snooze",
        "Print",
    ] {
        let (button, _) = tree.expect(Role::Button, name);
        assert!(
            tree.all(Role::Button)
                .iter()
                .any(|(id, node)| Tree::name(node).contains(name) && tree.is_under(*id, toolbar)),
            "{name} is in the toolbar ({button:?})"
        );
    }

    // Pressing a collapsed message opens it: its text is now readable.
    let (tree, jonas) = node(cx, Role::Button, "Jonas Weber, ");
    assert!(!tree.has(Role::Label, "Could we move the hiring plan earlier?"));
    press(cx, &tree, jonas);
    let (opened, _) = node(cx, Role::Heading, "Jonas Weber <");
    assert!(opened.has(Role::Label, "Could we move the hiring plan earlier?"));
}

#[gpui::test]
fn a_press_through_accessibility_does_what_the_mouse_does(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let total = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len());

    // Press the third conversation: the cursor goes there.
    let before = tree(cx);
    let (list, _) = before.expect(Role::ListBox, "Inbox");
    let third = before
        .all(Role::ListBoxOption)
        .into_iter()
        .find(|(id, node)| before.is_under(*id, list) && node.position_in_set() == Some(2))
        .map(|(id, _)| id)
        .expect("the third row is on screen");
    press(cx, &before, third);
    let selected = shell.read_with(cx, |shell, cx| {
        shell.thread_list().read(cx).selected_index()
    });
    assert_eq!(selected, 2);
    let subject = support::cursor_thread(&shell, cx).subject;
    assert!(tree(cx).focused_name().contains(&subject));

    // Open it and press the reader's Archive button: the conversation
    // leaves the Inbox through the same action as the `e` key.
    keys(cx, "enter");
    let (opened, archive) = node(cx, Role::Button, "Archive");
    assert_eq!(opened.nodes[&archive].keyboard_shortcut(), Some("e"));
    press(cx, &opened, archive);
    let left = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len());
    assert_eq!(left, total - 1);
    let after = tree(cx);
    assert!(!after.has(Role::ListBoxOption, &subject), "the row is gone");
    // The undo toast is a live region: it is spoken when it appears, and
    // its action is a button.
    let (_, toast) = after.expect(Role::Status, "rchived");
    assert_eq!(toast.live(), Some(Live::Polite));
    let (_, undo) = after.expect(Role::Button, "Undo");
    assert!(undo.supports_action(Action::Click));
    let (after, undo) = node(cx, Role::Button, "Undo");
    press(cx, &after, undo);
    let back = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len());
    assert_eq!(back, total);

    // The search field in the toolbar is a button that opens search.
    let (bar, search) = node(cx, Role::Button, "Search mail");
    press(cx, &bar, search);
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
}

#[gpui::test]
fn announcements_are_live_regions_and_carry_no_secrets(cx: &mut TestAppContext) {
    let (_shell, cx) = open(cx);

    // A sentence with no element of its own (new mail).
    assert_eq!(
        rumomail_app::state::new_mail_announcement(1, None),
        "1 new message"
    );
    assert_eq!(
        rumomail_app::state::new_mail_announcement(3, Some("Work")),
        "3 new messages in Work"
    );
    cx.update(|_, cx| a11y::announce("3 new messages in Work", cx));
    let spoken = tree(cx);
    let (first, status) = spoken.expect(Role::Status, "3 new messages in Work");
    assert_eq!(status.live(), Some(Live::Polite));
    // The same sentence again is a new node, so it is spoken again.
    cx.update(|_, cx| a11y::announce("3 new messages in Work", cx));
    let again = tree(cx);
    let (second, _) = again.expect(Role::Status, "3 new messages in Work");
    assert_ne!(first, second);
    assert_eq!(
        again
            .all(Role::Status)
            .iter()
            .filter(|(_, n)| n.live().is_some())
            .count(),
        1
    );
    // It leaves the tree after a while and is remembered as the last one.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(9));
    assert!(!tree(cx).has(Role::Status, "3 new messages"));
    let last = cx.update(|_, cx| a11y::announcer(cx).unwrap().read(cx).last().cloned());
    assert_eq!(last.as_deref(), Some("3 new messages in Work"));

    // Toasts are spoken; failures interrupt.
    cx.update(|_, cx| {
        toast::show(Toast::new("One-time code copied"), cx);
        toast::show(Toast::error("A change could not be saved: offline"), cx);
    });
    let toasts = tree(cx);
    let (_, copied) = toasts.expect(Role::Status, "One-time code copied");
    assert_eq!(copied.live(), Some(Live::Polite));
    let (_, failed) = toasts.expect(Role::Status, "A change could not be saved");
    assert_eq!(failed.live(), Some(Live::Assertive));
    assert!(toasts.has(Role::Button, "Dismiss"));
}

#[gpui::test]
fn new_mail_is_announced_by_count_and_account_only(cx: &mut TestAppContext) {
    hang_guard::arm();
    let (shell, provider, cx) = support::open_shell(cx);
    cx.simulate_accessibility_activation();
    let account = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).accounts()[0].clone()
    });
    provider.publish(rumomail_core::ServiceEvent::NewMail {
        account_id: account.id,
        message_ids: vec![
            rumomail_core::MessageId::new("m-new-1"),
            rumomail_core::MessageId::new("m-new-2"),
        ],
    });
    let tree = tree(cx);
    let (_, status) = tree.expect(Role::Status, "2 new messages in ");
    assert_eq!(status.live(), Some(Live::Polite));
    assert_eq!(
        Tree::name(status),
        format!("2 new messages in {}", account.tag())
    );
}

#[gpui::test]
fn overlays_are_named_dialogs_with_labelled_fields(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);

    // Command palette: a dialog, a text field with the keyboard, results
    // as options; moving the selection is spoken.
    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    let palette = tree(cx);
    let (dialog, _) = palette.expect(Role::Dialog, "Command palette");
    let field = palette.focused().expect("the query field has focus");
    assert_eq!(field.role(), Role::TextInput);
    assert!(palette.is_under(palette.focus, dialog));
    assert!(!Tree::name(field).is_empty(), "the field has a name");
    let options: Vec<_> = palette
        .all(Role::ListBoxOption)
        .into_iter()
        .filter(|(id, _)| palette.is_under(*id, dialog))
        .collect();
    assert!(options.len() > 5);
    assert_eq!(options[0].1.is_selected(), Some(true));
    type_text(cx, "compose");
    let typed = tree(cx);
    assert_eq!(typed.focused().unwrap().value(), Some("compose"));
    assert!(typed.has(Role::ListBoxOption, "Compose"));
    keys(cx, "down");
    let moved = tree(cx);
    let (dialog, _) = moved.expect(Role::Dialog, "Command palette");
    let (_, selected) = moved
        .all(Role::ListBoxOption)
        .into_iter()
        .find(|(id, node)| moved.is_under(*id, dialog) && node.is_selected() == Some(true))
        .expect("a selected result");
    let (_, spoken) = moved
        .all(Role::Status)
        .into_iter()
        .find(|(_, node)| node.live().is_some())
        .expect("the move was announced");
    assert_eq!(Tree::name(spoken), Tree::name(selected));
    keys(cx, "escape");

    // Search.
    keys(cx, "/");
    let search = tree(cx);
    search.expect(Role::Dialog, "Search mail");
    assert_eq!(search.focused().unwrap().role(), Role::TextInput);
    type_text(cx, "invoice");
    let results = tree(cx);
    assert!(
        results.has(Role::ListBoxOption, "Invoice 2026-118"),
        "{:#?}",
        results.names(Role::ListBoxOption)
    );
    assert!(results.has(Role::Label, "Searching "));
    keys(cx, "escape");

    // Keyboard shortcuts.
    keys(cx, "?");
    let help = tree(cx);
    help.expect(Role::Dialog, "Keyboard shortcuts");
    assert!(
        help.has(Role::ListItem, "Compose, "),
        "{:#?}",
        help.names(Role::ListItem)
    );
    assert!(help.all(Role::List).len() >= 4);
    keys(cx, "escape");

    // Composer: every field is named.
    keys(cx, "c");
    let composer = tree(cx);
    for (role, name) in [
        (Role::TextInput, "To"),
        (Role::TextInput, "Subject"),
        (Role::MultilineTextInput, "Message"),
    ] {
        assert!(
            composer
                .all(role)
                .iter()
                .any(|(_, n)| n.label() == Some(name)),
            "no {role:?} labelled {name}: {:#?}",
            composer.names(role)
        );
    }
    assert!(composer.has(Role::Group, "To recipients, none yet"));
    assert!(composer.has(Role::Toolbar, "Formatting"));
    assert!(composer.has(Role::Button, "Send"));
    assert_eq!(composer.focused().unwrap().label(), Some("To"));
    type_text(cx, "grace@engine-project.example");
    keys(cx, "enter tab");
    type_text(cx, "Hello");
    let filled = tree(cx);
    let (_, to) = filled.expect(Role::Group, "To recipients: ");
    assert!(
        Tree::name(to).contains("grace@engine-project.example"),
        "{}",
        Tree::name(to)
    );
    assert!(
        filled.has(Role::Button, "Remove "),
        "{:#?}",
        filled.names(Role::Button)
    );
    let subject = filled.focused().unwrap();
    assert_eq!(
        (subject.label(), subject.value()),
        (Some("Subject"), Some("Hello"))
    );
}

#[gpui::test]
fn settings_rows_say_their_value_and_never_a_secret(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    keys(cx, "cmd-,");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
    let mut seen_switch = false;
    let mut seen_choice = false;
    let pages = tree(cx).all(Role::Tab).len();
    assert!(pages >= 6, "{pages} settings pages");
    // Walk every page with a client attached (ids stay unique), and check
    // what the rows say.
    for _ in 0..pages {
        let page = tree(cx);
        let (settings, _) = page.expect(Role::Group, "Settings, ");
        let (current, _) = page
            .all(Role::Tab)
            .into_iter()
            .find(|(_, node)| node.is_selected() == Some(true))
            .expect("one page is current");
        assert!(page.is_under(current, settings));
        // The cursor row is the focused node of the settings list.
        assert!(
            page.is_under(page.focus, settings),
            "{}",
            page.focused_name()
        );
        for (_, node) in page.all(Role::Switch) {
            seen_switch = true;
            assert!(node.toggled().is_some(), "{} has a state", Tree::name(node));
        }
        seen_choice |= !page.all(Role::RadioButton).is_empty();
        assert!(!page.text().contains("••••"), "bullets are not spoken");
        keys(cx, "tab");
    }
    assert!(seen_switch && seen_choice);
}

#[gpui::test]
fn a_typed_password_never_reaches_the_tree(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    shell.update_in(cx, |shell, window, cx| shell.open_add_account(window, cx));
    let form = tree(cx);
    form.expect(Role::Group, "Add");
    let (_, email) = form
        .all(Role::TextInput)
        .into_iter()
        .find(|(_, node)| node.label() == Some("E-mail"))
        .expect("the address field is labelled");
    assert_eq!(email.value(), Some(""));
    let (_, password) = form
        .all(Role::PasswordInput)
        .into_iter()
        .next()
        .expect("the password is a secure field");
    assert!(
        Tree::name(password).contains("password"),
        "{}",
        Tree::name(password)
    );
    // The guidance is readable text.
    assert!(form.has(Role::Label, "app password"));
    type_text(cx, "ada@gmail.com");
    keys(cx, "tab");
    type_text(cx, "abcdefghijklmnop");
    let typed = tree(cx);
    assert!(typed.text().contains("ada@gmail.com"));
    assert!(
        !typed.text().contains("abcdefghijklmnop"),
        "the password is in the accessibility tree"
    );
    let (_, password) = typed.all(Role::PasswordInput).into_iter().next().unwrap();
    // An empty value, typed or not: never the placeholder (which the
    // adapter would otherwise read off the drawn text), never the secret.
    assert_eq!(password.value(), Some(""));
    assert_eq!(password.placeholder(), Some(APP_PASSWORD_EXAMPLE));
    let (_, empty) = form.all(Role::PasswordInput).into_iter().next().unwrap();
    assert_eq!(empty.value(), Some(""));
}

/// The example the app-password field shows as its placeholder.
const APP_PASSWORD_EXAMPLE: &str = "abcd efgh ijkl mnop";

#[gpui::test]
fn pickers_and_the_other_list_views_are_readable(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);

    // Label picker: options with their state; moving is announced.
    keys(cx, "l");
    let picker = tree(cx);
    let (dialog, _) = picker
        .all(Role::Dialog)
        .into_iter()
        .next()
        .expect("the picker is a dialog");
    let options: Vec<_> = picker
        .all(Role::ListBoxOption)
        .into_iter()
        .filter(|(id, _)| picker.is_under(*id, dialog))
        .collect();
    assert!(!options.is_empty());
    assert!(
        options
            .iter()
            .all(|(_, node)| Tree::name(node).contains("applied")),
        "{:#?}",
        options
            .iter()
            .map(|(_, n)| Tree::name(n))
            .collect::<Vec<_>>()
    );
    keys(cx, "down");
    assert!(
        tree(cx)
            .all(Role::Status)
            .iter()
            .any(|(_, node)| node.live().is_some() && Tree::name(node).contains("applied"))
    );
    keys(cx, "escape");

    // Snooze picker.
    keys(cx, "h");
    let snooze = tree(cx);
    assert!(!snooze.all(Role::Dialog).is_empty());
    assert!(
        snooze.has(Role::ListBoxOption, "Tomorrow"),
        "{:#?}",
        snooze.names(Role::ListBoxOption)
    );
    keys(cx, "escape");

    // Outbox and Contacts replace the conversation rows.
    keys(cx, "g c");
    let contacts = tree(cx);
    let (list, _) = contacts.expect(Role::ListBox, "Contacts");
    let people: Vec<_> = contacts
        .all(Role::ListBoxOption)
        .into_iter()
        .filter(|(id, _)| contacts.is_under(*id, list))
        .collect();
    assert!(!people.is_empty());
    assert!(Tree::name(people[0].1).contains('@'));
    assert_eq!(contacts.focus, people[0].0, "the cursor row is focused");
    keys(cx, "g o");
    let outbox = tree(cx);
    outbox.expect(Role::ListBox, "Outbox");

    // The assistant panel.
    keys(cx, "g i cmd-j");
    let ai = tree(cx);
    ai.expect(Role::Complementary, "Assistant");
    assert!(ai.has(Role::Button, "Summarize"));
    let _ = shell;
}

#[gpui::test]
fn the_first_run_screen_reads_its_step(cx: &mut TestAppContext) {
    hang_guard::arm();
    let provider = rumomail_app::demo::DemoProvider::empty();
    let (_shell, cx) = support::open_services(
        rumomail_app::state::Services::from_demo(&provider, rumomail_app::demo::DemoAi::instant()),
        cx,
    );
    cx.simulate_accessibility_activation();
    let first = tree(cx);
    let (welcome, _) = first.expect(Role::Group, "Welcome, step 1 of 4");
    assert_eq!(
        first.focus, welcome,
        "the step is read when the window opens"
    );
    assert_eq!(first.all(Role::Heading).len(), 1);
    assert!(first.has(Role::Button, "Go straight to my account"));
    let (first, next) = node(cx, Role::Button, "Get started");
    press(cx, &first, next);
    let assistant = tree(cx);
    assistant.expect(Role::Group, "Welcome, step 2 of 4");
    assistant.expect(Role::Button, "Claude. ");
    assert!(assistant.has(Role::Button, "Go without AI"));
    let (dots, last) = node(cx, Role::Button, "Step 4: ");
    press(cx, &dots, last);
    let account = tree(cx);
    account.expect(Role::Group, "Welcome, step 4 of 4");
    assert!(account.has(Role::Button, "Add your account"));
    assert!(account.text().contains("app password"));
    assert!(!account.text().to_lowercase().contains("oauth"));
}
