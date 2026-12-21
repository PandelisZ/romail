//! The server's mailboxes and what they mean: SPECIAL-USE roles (RFC 6154),
//! with name-based guesses only where a plain server does not announce
//! them, and the mapping between folders and the contract's label ids.

use crate::proto::Untagged;
use rumomail_core::ids::LabelId;
use rumomail_core::model::system_labels as sys;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Inbox,
    /// Gmail's "All Mail".
    All,
    Sent,
    Drafts,
    Trash,
    Junk,
    /// A virtual "starred" view.
    Flagged,
    Important,
    Archive,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    /// Server name, decoded from modified UTF-7.
    pub name: String,
    pub role: Role,
    pub selectable: bool,
    /// Short stable id used inside message ids on servers without
    /// `X-GM-MSGID`.
    pub id: String,
}

/// 8 hex characters of SHA-256.
pub fn folder_id(name: &str) -> String {
    let digest = Sha256::digest(name.as_bytes());
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// 64 bits of SHA-256, for thread ids derived from a root `Message-ID`.
pub fn hash64(text: &str) -> u64 {
    let digest = Sha256::digest(text.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folders {
    /// The server speaks `X-GM-EXT-1`: labels, not folders.
    pub gmail: bool,
    pub delimiter: char,
    pub list: Vec<Folder>,
}

const GUESSES: [(Role, &[&str]); 5] = [
    (
        Role::Sent,
        &["sent", "sent items", "sent messages", "sent mail"],
    ),
    (Role::Drafts, &["drafts", "draft"]),
    (
        Role::Trash,
        &["trash", "deleted items", "deleted messages", "bin"],
    ),
    (Role::Junk, &["junk", "spam", "junk e-mail", "bulk mail"]),
    (Role::Archive, &["archive", "archives"]),
];

impl Folders {
    /// Build from the untagged responses of `LIST "" "*"`.
    pub fn from_list(untagged: &[Untagged], gmail: bool) -> Self {
        let mut delimiter = '/';
        let mut list: Vec<Folder> = Vec::new();
        for u in untagged {
            let Untagged::List {
                attrs,
                delimiter: d,
                name,
            } = u
            else {
                continue;
            };
            if let Some(d) = d {
                delimiter = *d;
            }
            let has = |a: &str| attrs.iter().any(|x| x == a);
            let role = if name.eq_ignore_ascii_case("INBOX") {
                Role::Inbox
            } else if has("\\all") || has("\\allmail") {
                Role::All
            } else if has("\\sent") {
                Role::Sent
            } else if has("\\drafts") {
                Role::Drafts
            } else if has("\\trash") {
                Role::Trash
            } else if has("\\junk") || has("\\spam") {
                Role::Junk
            } else if has("\\flagged") || has("\\starred") {
                Role::Flagged
            } else if has("\\important") {
                Role::Important
            } else if has("\\archive") {
                Role::Archive
            } else {
                Role::Other
            };
            let name = if role == Role::Inbox {
                "INBOX".to_owned()
            } else {
                name.clone()
            };
            if list.iter().any(|f| f.name == name) {
                continue;
            }
            list.push(Folder {
                id: folder_id(&name),
                name,
                role,
                selectable: !has("\\noselect") && !has("\\nonexistent"),
            });
        }
        let mut folders = Folders {
            gmail,
            delimiter,
            list,
        };
        if !gmail {
            // Servers without SPECIAL-USE: recognise the usual names.
            for (role, names) in GUESSES {
                if folders.by_role(role).is_some() {
                    continue;
                }
                let found = folders.list.iter().position(|f| {
                    f.role == Role::Other
                        && f.selectable
                        && names.contains(
                            &f.name
                                .rsplit(delimiter)
                                .next()
                                .unwrap_or("")
                                .to_ascii_lowercase()
                                .as_str(),
                        )
                });
                if let Some(i) = found {
                    folders.list[i].role = role;
                }
            }
        }
        folders
    }

    pub fn by_role(&self, role: Role) -> Option<&Folder> {
        self.list.iter().find(|f| f.role == role && f.selectable)
    }

    pub fn by_name(&self, name: &str) -> Option<&Folder> {
        self.list.iter().find(|f| f.name == name)
    }

    pub fn by_id(&self, id: &str) -> Option<&Folder> {
        self.list.iter().find(|f| f.id == id)
    }

    pub fn inbox(&self) -> &str {
        "INBOX"
    }

    /// The mailboxes incremental sync follows. Gmail: All Mail, Trash and
    /// Spam (a message is in exactly one of them). Other servers: every
    /// selectable folder that is not a virtual view.
    pub fn sync_set(&self) -> Vec<&Folder> {
        if self.gmail {
            [Role::All, Role::Trash, Role::Junk]
                .into_iter()
                .filter_map(|role| self.by_role(role))
                .collect()
        } else {
            let mut set: Vec<&Folder> = self
                .list
                .iter()
                .filter(|f| {
                    f.selectable && !matches!(f.role, Role::All | Role::Flagged | Role::Important)
                })
                .collect();
            // Inbox first: it is what people look at.
            set.sort_by_key(|f| f.role != Role::Inbox);
            set
        }
    }

    /// The prefix of Gmail's own folders (`[Gmail]/`), from wherever the
    /// All Mail folder lives.
    fn gmail_prefix(&self) -> Option<String> {
        let all = self.by_role(Role::All)?;
        let cut = all.name.find(self.delimiter)?;
        Some(all.name[..=cut].to_owned())
    }

    /// Whether `folder` is a user label (Gmail) or user folder.
    pub fn is_user_label(&self, folder: &Folder) -> bool {
        if folder.role != Role::Other {
            return false;
        }
        match self.gmail_prefix() {
            Some(prefix) if self.gmail => {
                !folder.name.starts_with(&prefix)
                    && folder.name != prefix.trim_end_matches(self.delimiter)
            }
            _ => true,
        }
    }

    /// The label a folder stands for on a server without Gmail labels.
    pub fn label_of(&self, folder: &Folder) -> LabelId {
        LabelId::new(match folder.role {
            Role::Inbox => sys::INBOX,
            Role::Sent => sys::SENT,
            Role::Drafts => sys::DRAFT,
            Role::Trash => sys::TRASH,
            Role::Junk => sys::SPAM,
            _ => return LabelId::new(self.display_name(&folder.name)),
        })
    }

    /// Folder name with `/` as the hierarchy separator, as labels are
    /// written everywhere else in the product.
    pub fn display_name(&self, server_name: &str) -> String {
        if self.delimiter == '/' {
            server_name.to_owned()
        } else {
            server_name.replace(self.delimiter, "/")
        }
    }

    /// The server name for a label name written with `/`.
    pub fn server_name(&self, label_name: &str) -> String {
        if self.delimiter == '/' {
            label_name.to_owned()
        } else {
            label_name.replace('/', &self.delimiter.to_string())
        }
    }

    /// The folder a label id stands for (system ids by role, anything else
    /// by name).
    pub fn folder_for_label(&self, label: &str) -> Option<&Folder> {
        let role = match label {
            sys::INBOX => Some(Role::Inbox),
            sys::SENT => Some(Role::Sent),
            sys::DRAFT => Some(Role::Drafts),
            sys::TRASH => Some(Role::Trash),
            sys::SPAM => Some(Role::Junk),
            _ => None,
        };
        match role {
            Some(role) => self.by_role(role),
            None => self
                .by_name(&self.server_name(label))
                .filter(|f| f.selectable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(name: &str, attrs: &[&str], delimiter: char) -> Untagged {
        Untagged::List {
            attrs: attrs.iter().map(|a| a.to_ascii_lowercase()).collect(),
            delimiter: Some(delimiter),
            name: name.to_owned(),
        }
    }

    #[test]
    fn gmail_folders_are_found_by_special_use_not_by_name() {
        // A German Gmail account: names are localised, attributes are not.
        let folders = Folders::from_list(
            &[
                list("INBOX", &["\\HasNoChildren"], '/'),
                list("[Gmail]", &["\\Noselect", "\\HasChildren"], '/'),
                list("[Gmail]/Alle Nachrichten", &["\\All"], '/'),
                list("[Gmail]/Papierkorb", &["\\Trash"], '/'),
                list("[Gmail]/Spam", &["\\Junk"], '/'),
                list("[Gmail]/Entwürfe", &["\\Drafts"], '/'),
                list("[Gmail]/Gesendet", &["\\Sent"], '/'),
                list("[Gmail]/Markiert", &["\\Flagged"], '/'),
                list("[Gmail]/Wichtig", &["\\Important"], '/'),
                list("Projekte", &["\\HasChildren"], '/'),
                list("Projekte/Atlas", &[], '/'),
            ],
            true,
        );
        assert_eq!(
            folders.by_role(Role::All).unwrap().name,
            "[Gmail]/Alle Nachrichten"
        );
        assert_eq!(
            folders
                .sync_set()
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "[Gmail]/Alle Nachrichten",
                "[Gmail]/Papierkorb",
                "[Gmail]/Spam"
            ]
        );
        let user: Vec<&str> = folders
            .list
            .iter()
            .filter(|f| folders.is_user_label(f))
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(user, vec!["Projekte", "Projekte/Atlas"]);
        assert!(!folders.by_name("[Gmail]").unwrap().selectable);
    }

    #[test]
    fn plain_servers_map_folders_to_labels() {
        let folders = Folders::from_list(
            &[
                list("inbox", &[], '.'),
                list("INBOX.Sent", &["\\Sent"], '.'),
                list("INBOX.Drafts", &[], '.'),
                list("INBOX.Deleted Items", &[], '.'),
                list("INBOX.Work.Atlas", &[], '.'),
                list("Shared", &["\\Noselect"], '.'),
            ],
            false,
        );
        assert_eq!(folders.delimiter, '.');
        assert_eq!(folders.by_role(Role::Inbox).unwrap().name, "INBOX");
        assert_eq!(folders.by_role(Role::Sent).unwrap().name, "INBOX.Sent");
        // Guessed from the usual names.
        assert_eq!(folders.by_role(Role::Drafts).unwrap().name, "INBOX.Drafts");
        assert_eq!(
            folders.by_role(Role::Trash).unwrap().name,
            "INBOX.Deleted Items"
        );
        assert!(folders.by_role(Role::Junk).is_none());
        let atlas = folders.by_name("INBOX.Work.Atlas").unwrap();
        assert_eq!(folders.label_of(atlas).as_str(), "INBOX/Work/Atlas");
        assert_eq!(
            folders.folder_for_label("INBOX/Work/Atlas").unwrap().name,
            "INBOX.Work.Atlas"
        );
        assert_eq!(folders.folder_for_label("TRASH").unwrap().role, Role::Trash);
        assert!(folders.folder_for_label("Shared").is_none());
        assert_eq!(folders.sync_set()[0].name, "INBOX");
        assert_eq!(folders.sync_set().len(), 5);
        assert_eq!(folders.by_id(&atlas.id).unwrap().name, atlas.name);
        assert_eq!(folder_id("INBOX").len(), 8);
        assert_ne!(hash64("<a@b>"), hash64("<a@c>"));
    }
}
