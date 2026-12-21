//! Label hierarchy helpers.
//!
//! Gmail labels are flat: nesting is only a naming convention, `a/b/c` being
//! the child `c` of `a/b`. Everything that needs the tree (sidebar, label
//! picker, rename/nest/delete of a subtree) derives it from names with the
//! functions here, so every crate agrees on the rules:
//!
//! * the separator is `/`; segments are compared case-insensitively;
//! * only **user** labels nest; system labels are always top-level;
//! * a parent that does not exist as a label of its own (`a/b` without `a`)
//!   still gets a tree node, with `label: None`;
//! * renaming or nesting a label renames its whole subtree
//!   ([`rename_plan`]): Gmail's API renames only the one label it is given,
//!   so the service issues one update per entry of the plan.

use crate::error::{Error, Result};
use crate::ids::LabelId;
use crate::model::Label;
use std::collections::HashMap;

/// Separator between the segments of a nested label name.
pub const LABEL_SEPARATOR: char = '/';

/// Gmail's limit on a label's full name, in characters.
pub const MAX_LABEL_NAME_CHARS: usize = 225;

/// Gmail user labels RumoMail creates for its own features, so the state they
/// carry is visible to (and survives in) every other mail client.
///
/// They are ordinary user labels as far as Gmail is concerned: created on
/// first use through the outbox (`Mutation::CreateLabel`, hidden from the
/// label list: [`ReservedLabel::spec`]), found again **by name** after a
/// reinstall or on a second Mac, and resolved per account
/// (`MailStore::reserved_label`). Views hide them from label chips, the label
/// pickers and the label manager; the sidebar shows "Snoozed" as a system
/// row instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservedLabel {
    /// Threads hidden until a wake time; see [`crate::snooze`].
    Snoozed,
    /// Muted threads: new replies skip the Inbox. Gmail's own mute state is
    /// not settable through its API, so RumoMail keeps mute as this label and
    /// the sync worker archives new mail in a thread that carries it (and
    /// does not announce it as new mail).
    Muted,
}

/// Parent of the reserved labels on the mail server (`Romail/Snoozed`,
/// `Romail/Muted`).
///
/// **Stored-data identifier, kept from Romail 0.2.x:** these labels exist
/// on users' Gmail and IMAP accounts and carry their snoozes and mutes;
/// they are found again by name. Renaming them would orphan that state, so
/// they keep the old product name.
pub const RESERVED_LABEL_ROOT: &str = "Romail";

impl ReservedLabel {
    pub const ALL: [ReservedLabel; 2] = [ReservedLabel::Snoozed, ReservedLabel::Muted];

    /// The label's full Gmail name.
    pub fn name(self) -> &'static str {
        match self {
            ReservedLabel::Snoozed => "Romail/Snoozed",
            ReservedLabel::Muted => "Romail/Muted",
        }
    }

    /// What the UI calls the view.
    pub fn title(self) -> &'static str {
        match self {
            ReservedLabel::Snoozed => "Snoozed",
            ReservedLabel::Muted => "Muted",
        }
    }

    /// The reserved label a Gmail label name denotes, if any (names compare
    /// like all label names: case-insensitively).
    pub fn from_name(name: &str) -> Option<ReservedLabel> {
        Self::ALL
            .into_iter()
            .find(|r| label_names_match(r.name(), name))
    }

    /// Whether `name` is a reserved label or the `Romail` parent that only
    /// exists to group them.
    pub fn is_reserved_name(name: &str) -> bool {
        Self::from_name(name).is_some() || label_names_match(name, RESERVED_LABEL_ROOT)
    }

    /// The spec the label is created with: hidden from Gmail's label list,
    /// no colour.
    pub fn spec(self) -> crate::backend::LabelSpec {
        crate::backend::LabelSpec {
            name: self.name().to_owned(),
            color: None,
            show_in_sidebar: false,
        }
    }

    /// This reserved label among an account's labels.
    pub fn find_in(self, labels: &[Label]) -> Option<&Label> {
        labels
            .iter()
            .find(|l| !l.is_system() && label_names_match(&l.name, self.name()))
    }
}

/// **(A12)** Whether `label` may be offered to the user or an agent as a
/// label to apply, move to or list: not a system label (`INBOX`, `STARRED`,
/// …) and not one of RumoMail's reserved labels (`Romail/Snoozed`,
/// `Romail/Muted`, their `Romail` parent), which only RumoMail's own snooze
/// and mute set. The Snoozed and Muted views keep their own entries.
pub fn is_user_label(label: &Label) -> bool {
    !label.is_system() && !ReservedLabel::is_reserved_name(&label.name)
}

/// **(A12)** The labels of one account that pickers, the palette, MCP label
/// listing and the canvas tools offer: [`is_user_label`], in the given
/// order.
pub fn user_labels(labels: &[Label]) -> impl Iterator<Item = &Label> {
    labels.iter().filter(|label| is_user_label(label))
}

/// The segments of a label name: `"a/b/c"` -> `["a", "b", "c"]`.
pub fn label_segments(name: &str) -> Vec<&str> {
    name.split(LABEL_SEPARATOR).collect()
}

/// The last segment: `"a/b/c"` -> `"c"`.
pub fn label_leaf(name: &str) -> &str {
    name.rsplit(LABEL_SEPARATOR).next().unwrap_or(name)
}

/// The parent's full name: `"a/b/c"` -> `Some("a/b")`, `"a"` -> `None`.
pub fn label_parent(name: &str) -> Option<&str> {
    name.rfind(LABEL_SEPARATOR).map(|i| &name[..i])
}

/// Nesting depth: 0 for a top-level label.
pub fn label_depth(name: &str) -> usize {
    name.matches(LABEL_SEPARATOR).count()
}

/// `parent/leaf`, or just `leaf` at the top level.
pub fn join_label(parent: Option<&str>, leaf: &str) -> String {
    match parent {
        Some(p) if !p.is_empty() => format!("{p}{LABEL_SEPARATOR}{leaf}"),
        _ => leaf.to_owned(),
    }
}

/// Whether two label names denote the same label (Gmail label names are
/// case-insensitive). Also the matching rule for shared labels.
pub fn label_names_match(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Whether `name` lies strictly below `ancestor` in the tree.
pub fn is_label_descendant(name: &str, ancestor: &str) -> bool {
    let (name, ancestor) = (name.to_lowercase(), ancestor.to_lowercase());
    name.len() > ancestor.len()
        && name.starts_with(&ancestor)
        && name[ancestor.len()..].starts_with(LABEL_SEPARATOR)
}

/// Clean up a user-typed label name: trims the name and every segment.
/// `Error::Invalid` (user-presentable) if it is empty, has an empty segment,
/// is too long, or collides with a system label name.
pub fn validate_label_name(input: &str) -> Result<String> {
    let segments: Vec<&str> = input.split(LABEL_SEPARATOR).map(str::trim).collect();
    if segments.iter().any(|s| s.is_empty()) {
        return Err(Error::Invalid(if input.trim().is_empty() {
            "A label needs a name.".into()
        } else {
            "A label name cannot start or end with \"/\" or contain \"//\".".into()
        }));
    }
    let name = segments.join("/");
    if name.chars().count() > MAX_LABEL_NAME_CHARS {
        return Err(Error::Invalid(format!(
            "A label name can be at most {MAX_LABEL_NAME_CHARS} characters long."
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "A label name cannot contain control characters.".into(),
        ));
    }
    const RESERVED: [&str; 12] = [
        "inbox",
        "sent",
        "draft",
        "drafts",
        "trash",
        "spam",
        "starred",
        "unread",
        "important",
        "chat",
        "chats",
        "all mail",
    ];
    if RESERVED.contains(&name.to_lowercase().as_str()) {
        return Err(Error::Invalid(format!(
            "\"{name}\" is reserved by Gmail; choose another name."
        )));
    }
    Ok(name)
}

/// User labels of `labels` strictly below the label called `name`.
pub fn label_descendants<'a>(labels: &'a [Label], name: &str) -> Vec<&'a Label> {
    labels
        .iter()
        .filter(|l| !l.is_system() && is_label_descendant(&l.name, name))
        .collect()
}

/// The renames needed to give label `id` the full name `new_name`, taking
/// its subtree along: the label itself first, then every descendant with its
/// prefix replaced. Covers rename (`a/b` -> `a/c`), nest (`b` -> `a/b`) and
/// un-nest (`a/b` -> `b`).
///
/// Errors (`Error::Invalid`, user-presentable): unknown or system label,
/// invalid name, moving a label below itself, or a resulting name that
/// another label already has.
pub fn rename_plan(
    labels: &[Label],
    id: &LabelId,
    new_name: &str,
) -> Result<Vec<(LabelId, String)>> {
    let label = labels
        .iter()
        .find(|l| &l.id == id)
        .ok_or_else(|| Error::Invalid("That label no longer exists.".into()))?;
    if label.is_system() {
        return Err(Error::Invalid(
            "System labels cannot be renamed or moved.".into(),
        ));
    }
    let new_name = validate_label_name(new_name)?;
    if is_label_descendant(&new_name, &label.name) {
        return Err(Error::Invalid(
            "A label cannot be moved below itself.".into(),
        ));
    }
    let mut plan = vec![(label.id.clone(), new_name.clone())];
    for child in label_descendants(labels, &label.name) {
        // `is_label_descendant` guarantees the prefix (ASCII-case-insensitively
        // equal, same byte length for the cases Gmail produces); fall back to
        // char counting to stay on a boundary for exotic case mappings.
        let skip = label.name.chars().count();
        let suffix: String = child.name.chars().skip(skip).collect();
        plan.push((child.id.clone(), format!("{new_name}{suffix}")));
    }
    let moving: Vec<&LabelId> = plan.iter().map(|(id, _)| id).collect();
    for (_, target) in &plan {
        let clash = labels.iter().any(|other| {
            !moving.contains(&&other.id)
                && !other.is_system()
                && label_names_match(&other.name, target)
        });
        if clash {
            return Err(Error::Invalid(format!(
                "A label named \"{target}\" already exists."
            )));
        }
    }
    Ok(plan)
}

/// One node of the label tree shown in the sidebar and the label picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelTreeNode {
    /// Full name (`a/b`), in the casing of the label or, for an implicit
    /// parent, of the first child that mentioned it.
    pub name: String,
    /// Last segment, what the row displays.
    pub leaf: String,
    /// 0 for top-level nodes.
    pub depth: usize,
    /// `None` for an implicit parent (no label of that exact name exists).
    pub label: Option<Label>,
    /// Children, sorted by leaf name (case-insensitive).
    pub children: Vec<LabelTreeNode>,
    /// Unread threads of this label plus all descendants; what a collapsed
    /// node shows. (A thread carrying two labels of the subtree counts
    /// twice; exact enough for a badge.)
    pub subtree_unread: u32,
}

impl LabelTreeNode {
    /// Depth-first walk, parents before children. `expanded` decides whether
    /// a node's children are visited (collapsed subtrees are skipped).
    pub fn flatten<'a>(
        nodes: &'a [LabelTreeNode],
        expanded: &dyn Fn(&LabelTreeNode) -> bool,
        out: &mut Vec<&'a LabelTreeNode>,
    ) {
        for node in nodes {
            out.push(node);
            if !node.children.is_empty() && expanded(node) {
                Self::flatten(&node.children, expanded, out);
            }
        }
    }
}

/// Build the tree of an account's **user** labels (system labels in the
/// input are ignored). Hidden labels are included; callers filter on
/// `label.show_in_sidebar` as needed (a hidden parent with a visible child
/// should still be drawn).
pub fn build_label_tree(labels: &[Label]) -> Vec<LabelTreeNode> {
    let mut roots: Vec<LabelTreeNode> = Vec::new();
    let mut user: Vec<&Label> = labels.iter().filter(|l| !l.is_system()).collect();
    // Parents before children, so implicit nodes are only created when no
    // real label exists for a prefix.
    user.sort_by_cached_key(|l| (label_depth(&l.name), l.name.to_lowercase()));
    // Where each prefix already sits (normalised as `label_names_match`
    // compares: trimmed, case-insensitive), as indices from the roots: one
    // lookup per segment instead of a scan of its siblings, so hundreds of
    // labels on one level stay linear. Nodes are only appended until
    // `finish` sorts them, so the indices stay valid.
    let mut index: HashMap<String, Vec<usize>> = HashMap::new();
    fn level_at<'a>(roots: &'a mut Vec<LabelTreeNode>, at: &[usize]) -> &'a mut Vec<LabelTreeNode> {
        let mut level = roots;
        for &i in at {
            level = &mut level[i].children;
        }
        level
    }
    for label in user {
        let segments = label_segments(&label.name);
        let mut path = String::new();
        let mut key = String::new();
        let mut at: Vec<usize> = Vec::new();
        for (depth, segment) in segments.iter().enumerate() {
            if depth > 0 {
                path.push(LABEL_SEPARATOR);
                key.push(LABEL_SEPARATOR);
            }
            path.push_str(segment);
            key.push_str(&segment.trim().to_lowercase());
            let is_last = depth + 1 == segments.len();
            let here = match index.get(&key) {
                Some(here) => here.clone(),
                None => {
                    let level = level_at(&mut roots, &at);
                    level.push(LabelTreeNode {
                        name: path.clone(),
                        leaf: (*segment).to_owned(),
                        depth,
                        label: None,
                        children: Vec::new(),
                        subtree_unread: 0,
                    });
                    let mut here = at.clone();
                    here.push(level.len() - 1);
                    index.insert(key.clone(), here.clone());
                    here
                }
            };
            let (last, parents) = here.split_last().expect("at least one index");
            let node = &mut level_at(&mut roots, parents)[*last];
            if is_last && node.label.is_none() {
                node.label = Some(label.clone());
                node.name = label.name.clone();
                node.leaf = (*segment).to_owned();
            }
            at = here;
        }
    }
    fn finish(nodes: &mut [LabelTreeNode]) -> u32 {
        nodes.sort_by_cached_key(|n| n.leaf.to_lowercase());
        let mut total = 0u32;
        for node in nodes.iter_mut() {
            let own = node.label.as_ref().map_or(0, |l| l.threads_unread);
            node.subtree_unread = own.saturating_add(finish(&mut node.children));
            total = total.saturating_add(node.subtree_unread);
        }
        total
    }
    finish(&mut roots);
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AccountId;
    use crate::model::{LabelKind, LabelPrefs};

    fn label(id: &str, name: &str, unread: u32) -> Label {
        Label {
            account_id: AccountId(1),
            id: LabelId::new(id),
            name: name.into(),
            kind: if id.starts_with("Label_") {
                LabelKind::User
            } else {
                LabelKind::System
            },
            color: None,
            show_in_sidebar: true,
            threads_total: unread,
            threads_unread: unread,
            local: LabelPrefs::default(),
        }
    }

    #[test]
    fn name_helpers() {
        assert_eq!(label_segments("a/b/c"), vec!["a", "b", "c"]);
        assert_eq!(label_leaf("a/b/c"), "c");
        assert_eq!(label_leaf("solo"), "solo");
        assert_eq!(label_parent("a/b/c"), Some("a/b"));
        assert_eq!(label_parent("solo"), None);
        assert_eq!(label_depth("a/b/c"), 2);
        assert_eq!(join_label(Some("a/b"), "c"), "a/b/c");
        assert_eq!(join_label(None, "c"), "c");
        assert!(label_names_match(" Work ", "work"));
        assert!(is_label_descendant("Work/Clients/Acme", "work"));
        assert!(is_label_descendant("work/x", "Work"));
        assert!(!is_label_descendant("workshop/x", "work"));
        assert!(!is_label_descendant("work", "work"));
    }

    #[test]
    fn validation() {
        assert_eq!(
            validate_label_name("  Work / Clients ").unwrap(),
            "Work/Clients"
        );
        for bad in ["", "   ", "/a", "a/", "a//b", "Inbox", "TRASH", "a\nb"] {
            assert!(
                matches!(validate_label_name(bad), Err(Error::Invalid(_))),
                "{bad:?}"
            );
        }
        assert!(validate_label_name(&"x".repeat(MAX_LABEL_NAME_CHARS)).is_ok());
        assert!(validate_label_name(&"x".repeat(MAX_LABEL_NAME_CHARS + 1)).is_err());
        // A reserved word is fine as a nested segment.
        assert_eq!(validate_label_name("Work/Inbox").unwrap(), "Work/Inbox");
    }

    /// The indexed tree builder gives exactly the tree of the plain
    /// sibling-scanning one it replaced (kept here as the reference), on
    /// hundreds of labels with case and whitespace variants, implicit
    /// parents and children listed before their parents.
    #[test]
    fn the_indexed_tree_matches_the_sibling_scan_on_many_labels() {
        fn reference(labels: &[Label]) -> Vec<LabelTreeNode> {
            let mut roots: Vec<LabelTreeNode> = Vec::new();
            let mut user: Vec<&Label> = labels.iter().filter(|l| !l.is_system()).collect();
            user.sort_by_key(|l| (label_depth(&l.name), l.name.to_lowercase()));
            for label in user {
                let segments = label_segments(&label.name);
                let mut level = &mut roots;
                let mut path = String::new();
                for (depth, segment) in segments.iter().enumerate() {
                    if depth > 0 {
                        path.push(LABEL_SEPARATOR);
                    }
                    path.push_str(segment);
                    let is_last = depth + 1 == segments.len();
                    let pos = match level
                        .iter()
                        .position(|n| label_names_match(&n.leaf, segment))
                    {
                        Some(pos) => pos,
                        None => {
                            level.push(LabelTreeNode {
                                name: path.clone(),
                                leaf: (*segment).to_owned(),
                                depth,
                                label: None,
                                children: Vec::new(),
                                subtree_unread: 0,
                            });
                            level.len() - 1
                        }
                    };
                    if is_last && level[pos].label.is_none() {
                        level[pos].label = Some(label.clone());
                        level[pos].name = label.name.clone();
                        level[pos].leaf = (*segment).to_owned();
                    }
                    level = &mut level[pos].children;
                }
            }
            fn finish(nodes: &mut [LabelTreeNode]) -> u32 {
                nodes.sort_by_key(|n| n.leaf.to_lowercase());
                let mut total = 0u32;
                for node in nodes.iter_mut() {
                    let own = node.label.as_ref().map_or(0, |l| l.threads_unread);
                    node.subtree_unread = own.saturating_add(finish(&mut node.children));
                    total = total.saturating_add(node.subtree_unread);
                }
                total
            }
            finish(&mut roots);
            roots
        }
        let mut labels = vec![label("INBOX", "INBOX", 3)];
        let mut n = 0;
        for i in 0..400u32 {
            n += 1;
            labels.push(label(&format!("Label_{n}"), &format!("Top {i:03}"), i % 7));
        }
        for i in 0..60u32 {
            // Children whose parents are implicit, mentioned in other
            // casings, with stray spaces, and duplicates of a real label.
            for name in [
                format!("Proj {i}/Sub/Leaf"),
                format!("proj {i}/sub"),
                format!("PROJ {i} /Other"),
                format!("Top {i:03}/Child"),
                format!("top {i:03}"),
            ] {
                n += 1;
                labels.push(label(&format!("Label_{n}"), &name, n % 5));
            }
        }
        assert_eq!(build_label_tree(&labels), reference(&labels));
    }

    #[test]
    fn tree_nests_sorts_and_sums_unread() {
        let labels = vec![
            label("INBOX", "INBOX", 9),
            label("Label_3", "work/clients/acme", 2),
            label("Label_1", "Work", 1),
            label("Label_2", "Work/Clients", 0),
            label("Label_4", "archive/2024", 4),
            label("Label_5", "Zed", 0),
            label("Label_6", "work/Admin", 3),
        ];
        let tree = build_label_tree(&labels);
        let names: Vec<&str> = tree.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["archive", "Work", "Zed"]);

        let archive = &tree[0];
        assert!(archive.label.is_none(), "implicit parent");
        assert_eq!(archive.subtree_unread, 4);
        assert_eq!(archive.children[0].leaf, "2024");
        assert_eq!(archive.children[0].depth, 1);

        let work = &tree[1];
        assert_eq!(work.label.as_ref().unwrap().id.as_str(), "Label_1");
        assert_eq!(work.subtree_unread, 1 + 3 + 2);
        let kids: Vec<&str> = work.children.iter().map(|n| n.leaf.as_str()).collect();
        assert_eq!(kids, vec!["Admin", "Clients"]);
        assert_eq!(work.children[1].children[0].name, "work/clients/acme");
        assert_eq!(work.children[1].children[0].depth, 2);

        let mut all = Vec::new();
        LabelTreeNode::flatten(&tree, &|_| true, &mut all);
        assert_eq!(all.len(), 7);
        let mut collapsed = Vec::new();
        LabelTreeNode::flatten(&tree, &|n| n.name != "Work", &mut collapsed);
        let shown: Vec<&str> = collapsed.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(shown, vec!["archive", "archive/2024", "Work", "Zed"]);
    }

    #[test]
    fn rename_plan_moves_the_subtree() {
        let labels = vec![
            label("INBOX", "INBOX", 0),
            label("Label_1", "Work", 0),
            label("Label_2", "Work/Clients", 0),
            label("Label_3", "work/clients/acme", 0),
            label("Label_4", "Personal", 0),
            label("Label_5", "Workshop", 0),
        ];
        let plan = rename_plan(&labels, &LabelId::new("Label_1"), "Job").unwrap();
        assert_eq!(
            plan,
            vec![
                (LabelId::new("Label_1"), "Job".to_owned()),
                (LabelId::new("Label_2"), "Job/Clients".to_owned()),
                (LabelId::new("Label_3"), "Job/clients/acme".to_owned()),
            ]
        );
        // Nest under another label.
        let plan = rename_plan(&labels, &LabelId::new("Label_2"), "Personal/Clients").unwrap();
        assert_eq!(plan[0].1, "Personal/Clients");
        assert_eq!(plan[1].1, "Personal/Clients/acme");
        // Changing only the case of a label is allowed.
        assert!(rename_plan(&labels, &LabelId::new("Label_4"), "PERSONAL").is_ok());

        let err = |id: &str, name: &str| {
            matches!(
                rename_plan(&labels, &LabelId::new(id), name),
                Err(Error::Invalid(_))
            )
        };
        assert!(err("Label_1", "personal"), "name taken");
        assert!(err("Label_1", "Work/Sub"), "below itself");
        assert!(err("INBOX", "Mine"), "system label");
        assert!(err("Label_99", "X"), "unknown label");
        assert!(err("Label_4", "a//b"), "invalid name");
    }

    #[test]
    fn reserved_and_system_labels_are_never_user_labels() {
        let label = |id: &str, name: &str| self::tests::label(id, name, 0);
        let system = |id: &str| Label {
            kind: crate::model::LabelKind::System,
            ..label(id, id)
        };
        let all = [
            system("INBOX"),
            system("STARRED"),
            label("Label_1", "Projects/Atlas"),
            label("Label_2", "Romail/Snoozed"),
            label("Label_3", "romail/muted"),
            label("Label_4", "Romail"),
            label("Label_5", "Romaile"),
            // The new product name is not reserved.
            label("Label_6", "RumoMail"),
        ];
        let names: Vec<&str> = user_labels(&all).map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["Projects/Atlas", "Romaile", "RumoMail"]);
    }
}
