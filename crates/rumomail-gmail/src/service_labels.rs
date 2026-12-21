//! Label and shared-label operations of [`GmailService`] (requirements A-D).
//!
//! Everything here is optimistic: the cache changes at once, a
//! `Mutation::{Create,Update,Delete}Label` goes to the outbox, and the sync
//! worker pushes it to Gmail. Nothing in this file touches the network.

use super::Inner;
use crate::palette::{gmail_label_color, gmail_label_color_opt};
use crate::sync::{load_system_visibility, save_system_visibility};
use rumomail_core::backend::LabelSpec;
use rumomail_core::labels::{label_names_match, rename_plan, validate_label_name};
use rumomail_core::model::{LabelColor, LabelPrefs};
use rumomail_core::mutation::{ActionReceipt, LabelDelta, MailAction, Mutation};
use rumomail_core::service::ColorTarget;
use rumomail_core::shared::{
    SharedLabel, SharedLabelSpec, SharedLabelSuggestion, resolve_shared_delta, shared_label_of,
};
use rumomail_core::store::ChangeSet;
use rumomail_core::{
    AccountId, Error, Label, LabelId, Result, ServiceEvent, SharedLabelId, ThreadKey, Timestamp,
};
use std::collections::BTreeMap;

fn new_local_label_id() -> LabelId {
    LabelId::new(format!(
        "{}{}",
        rumomail_core::ids::LOCAL_ID_PREFIX,
        uuid::Uuid::new_v4()
    ))
}

fn normalized_color(color: Option<&LabelColor>) -> Result<Option<LabelColor>> {
    match color {
        None => Ok(None),
        Some(color) => color.normalized().map(Some).ok_or_else(|| {
            Error::Invalid(format!(
                "\"{}\" is not a colour (use #rrggbb).",
                color.background.trim()
            ))
        }),
    }
}

fn spec_of(label: &Label) -> LabelSpec {
    LabelSpec {
        name: label.name.clone(),
        color: label.color.clone(),
        show_in_sidebar: label.show_in_sidebar,
    }
}

impl Inner {
    fn label(&self, account: AccountId, id: &LabelId) -> Result<Label> {
        self.store
            .get_label(account, id)?
            .ok_or_else(|| Error::not_found(format!("label {id}")))
    }

    fn shared(&self, id: SharedLabelId) -> Result<SharedLabel> {
        self.store
            .get_shared_label(id)?
            .ok_or_else(|| Error::not_found(format!("shared label {}", id.0)))
    }

    fn label_edited(&self, account: AccountId, id: &LabelId) {
        self.publish(ServiceEvent::LabelEdited {
            account_id: account,
            label_id: id.clone(),
        });
        self.publish(ServiceEvent::LabelsChanged {
            account_id: account,
        });
    }

    fn shared_changed(&self, id: Option<SharedLabelId>) {
        self.publish(ServiceEvent::SharedLabelsChanged { id });
    }

    /// Apply a label-definition mutation locally, queue it and tell views.
    fn queue_label_edit(&self, account: AccountId, mutation: &Mutation) -> Result<ChangeSet> {
        let result = self
            .store
            .apply_local_mutation(account, mutation, Timestamp::now())?;
        if let Some(id) = mutation.label_id() {
            self.label_edited(account, id);
        }
        let mut threads = result.changes.clone();
        threads.labels_changed.clear();
        if !threads.is_empty() {
            self.publish(ServiceEvent::ThreadsChanged { changes: threads });
        }
        self.wake_outbox(account);
        Ok(result.changes)
    }

    fn check_name_free(labels: &[Label], name: &str, except: Option<&LabelId>) -> Result<()> {
        let clash = labels
            .iter()
            .any(|l| Some(&l.id) != except && label_names_match(&l.name, name));
        if clash {
            return Err(Error::Invalid(format!(
                "A label named \"{name}\" already exists."
            )));
        }
        Ok(())
    }

    // ----- labels ----------------------------------------------------------------

    pub(super) fn create_label_op(&self, account: AccountId, spec: &LabelSpec) -> Result<Label> {
        self.account(account)?;
        let name = validate_label_name(&spec.name)?;
        let labels = self.store.list_labels(account)?;
        Self::check_name_free(&labels, &name, None)?;
        let color = gmail_label_color_opt(spec.color.as_ref())?;
        let id = new_local_label_id();
        self.queue_label_edit(
            account,
            &Mutation::CreateLabel {
                label_id: id.clone(),
                spec: LabelSpec {
                    name,
                    color,
                    show_in_sidebar: spec.show_in_sidebar,
                },
            },
        )?;
        self.label(account, &id)
    }

    pub(super) fn update_label_op(
        &self,
        account: AccountId,
        id: &LabelId,
        spec: &LabelSpec,
    ) -> Result<Label> {
        let label = self.label(account, id)?;
        if label.is_system() {
            let same_name = spec.name == label.name || spec.name == label.display_name();
            if !same_name || spec.color != label.color {
                return Err(Error::Invalid(
                    "System labels cannot be renamed or recoloured in Gmail.".into(),
                ));
            }
            if spec.show_in_sidebar != label.show_in_sidebar {
                // Gmail does not allow editing system labels: keep the choice
                // locally and re-apply it on every label sync.
                let mut overrides = load_system_visibility(self.store.as_ref(), account);
                overrides.insert(id.as_str().to_owned(), spec.show_in_sidebar);
                save_system_visibility(self.store.as_ref(), account, &overrides)?;
                self.store.upsert_label(
                    account,
                    &rumomail_core::backend::RemoteLabel {
                        id: label.id.clone(),
                        name: label.name.clone(),
                        kind: label.kind,
                        color: label.color.clone(),
                        show_in_sidebar: spec.show_in_sidebar,
                    },
                )?;
                self.label_edited(account, id);
            }
            return self.label(account, id);
        }
        let name = validate_label_name(&spec.name)?;
        let color = gmail_label_color_opt(spec.color.as_ref())?;
        if name != label.name {
            let labels = self.store.list_labels(account)?;
            Self::check_name_free(&labels, &name, Some(id))?;
        }
        let spec = LabelSpec {
            name,
            color,
            show_in_sidebar: spec.show_in_sidebar,
        };
        if spec != spec_of(&label) {
            self.queue_label_edit(
                account,
                &Mutation::UpdateLabel {
                    label_id: id.clone(),
                    spec,
                },
            )?;
        }
        self.label(account, id)
    }

    pub(super) fn delete_label_op(&self, account: AccountId, id: &LabelId) -> Result<()> {
        let Some(label) = self.store.get_label(account, id)? else {
            return Ok(());
        };
        if label.is_system() {
            return Err(Error::Invalid("System labels cannot be deleted.".into()));
        }
        let linked = shared_label_of(&self.store.list_shared_labels()?, account, id).map(|s| s.id);
        self.queue_label_edit(
            account,
            &Mutation::DeleteLabel {
                label_id: id.clone(),
            },
        )?;
        if linked.is_some() {
            self.shared_changed(linked);
        }
        Ok(())
    }

    pub(super) fn rename_label_op(
        &self,
        account: AccountId,
        id: &LabelId,
        new_name: &str,
    ) -> Result<Label> {
        let labels = self.store.list_labels(account)?;
        let plan = rename_plan(&labels, id, new_name)?;
        for (label_id, name) in plan {
            let Some(label) = labels.iter().find(|l| l.id == label_id) else {
                continue;
            };
            if label.name == name {
                continue;
            }
            self.queue_label_edit(
                account,
                &Mutation::UpdateLabel {
                    label_id,
                    spec: LabelSpec {
                        name,
                        ..spec_of(label)
                    },
                },
            )?;
        }
        self.label(account, id)
    }

    pub(super) fn set_label_color_op(
        &self,
        account: AccountId,
        id: &LabelId,
        color: Option<&LabelColor>,
        target: ColorTarget,
    ) -> Result<Label> {
        let label = self.label(account, id)?;
        match target {
            ColorTarget::Local => {
                let prefs = LabelPrefs {
                    color_override: normalized_color(color)?,
                    ..label.local.clone()
                };
                if prefs != label.local {
                    self.store.set_label_prefs(account, id, &prefs)?;
                    self.label_edited(account, id);
                }
            }
            ColorTarget::Gmail => {
                if label.is_system() {
                    return Err(Error::Invalid(
                        "Gmail does not allow colours on system labels. Set the colour in RumoMail only instead.".into(),
                    ));
                }
                let color = gmail_label_color_opt(color)?;
                if color != label.color {
                    self.queue_label_edit(
                        account,
                        &Mutation::UpdateLabel {
                            label_id: id.clone(),
                            spec: LabelSpec {
                                color,
                                ..spec_of(&label)
                            },
                        },
                    )?;
                }
                if label.local.color_override.is_some() {
                    let prefs = LabelPrefs {
                        color_override: None,
                        ..label.local.clone()
                    };
                    self.store.set_label_prefs(account, id, &prefs)?;
                    self.label_edited(account, id);
                }
            }
        }
        self.label(account, id)
    }

    pub(super) fn set_label_prefs_op(
        &self,
        account: AccountId,
        id: &LabelId,
        prefs: &LabelPrefs,
    ) -> Result<Label> {
        let prefs = LabelPrefs {
            color_override: normalized_color(prefs.color_override.as_ref())?,
            ..prefs.clone()
        };
        self.store.set_label_prefs(account, id, &prefs)?;
        self.label_edited(account, id);
        self.label(account, id)
    }

    // ----- shared labels -----------------------------------------------------------

    /// The id of the account's `Romail/Snoozed` / `Romail/Muted` label,
    /// creating it (queued, hidden from the sidebar) on first use. The id is
    /// `local:` until the worker has created the label on the server; the
    /// mutations that use it are queued behind that and renamed with it.
    pub(super) fn reserved_label_id(
        &self,
        account: AccountId,
        which: rumomail_core::labels::ReservedLabel,
    ) -> Result<LabelId> {
        if let Some(label) = self.store.reserved_label(account, which)? {
            return Ok(label.id);
        }
        let id = new_local_label_id();
        self.queue_label_edit(
            account,
            &Mutation::CreateLabel {
                label_id: id.clone(),
                spec: which.spec(),
            },
        )?;
        Ok(id)
    }

    /// The account's user label called `name`, created (queued) if missing.
    fn find_or_create_label(&self, account: AccountId, name: &str) -> Result<LabelId> {
        let labels = self.store.list_labels(account)?;
        if let Some(existing) = labels
            .iter()
            .find(|l| !l.is_system() && label_names_match(&l.name, name))
        {
            return Ok(existing.id.clone());
        }
        let created = self.create_label_op(
            account,
            &LabelSpec {
                name: name.to_owned(),
                color: None,
                show_in_sidebar: true,
            },
        )?;
        Ok(created.id)
    }

    /// Link `account` by name unless it already participates.
    fn link_by_name(&self, shared: &SharedLabel, account: AccountId) -> Result<()> {
        if shared.includes_account(account) {
            return Ok(());
        }
        let label = self.find_or_create_label(account, &shared.name)?;
        self.store.link_shared_label(shared.id, account, &label)
    }

    pub(super) fn create_shared_label_op(
        &self,
        spec: &SharedLabelSpec,
        accounts: &[AccountId],
    ) -> Result<SharedLabel> {
        let name = validate_label_name(&spec.name)?;
        let color = normalized_color(spec.color.as_ref())?;
        for account in accounts {
            self.account(*account)?;
        }
        let created = self
            .store
            .create_shared_label(&SharedLabelSpec { name, color })?;
        for account in accounts {
            if let Err(e) = self.link_by_name(&self.shared(created.id)?, *account) {
                // Leave nothing half-made behind.
                let _ = self.store.delete_shared_label(created.id);
                return Err(e);
            }
        }
        self.shared_changed(Some(created.id));
        self.shared(created.id)
    }

    pub(super) fn promote_label_to_shared_op(
        &self,
        account: AccountId,
        label: &LabelId,
        also_link: &[AccountId],
    ) -> Result<SharedLabel> {
        let source = self.label(account, label)?;
        if source.is_system() {
            return Err(Error::Invalid(
                "System labels cannot be shared across accounts.".into(),
            ));
        }
        let all = self.store.list_shared_labels()?;
        let target = match shared_label_of(&all, account, label) {
            Some(already) => already.id,
            None => {
                let id = match all
                    .iter()
                    .find(|s| label_names_match(&s.name, &source.name))
                {
                    Some(existing) => existing.id,
                    None => {
                        self.store
                            .create_shared_label(&SharedLabelSpec {
                                name: source.name.clone(),
                                color: source.effective_color().cloned(),
                            })?
                            .id
                    }
                };
                self.store.link_shared_label(id, account, label)?;
                id
            }
        };
        for other in also_link {
            if *other != account {
                self.link_by_name(&self.shared(target)?, *other)?;
            }
        }
        self.shared_changed(Some(target));
        self.shared(target)
    }

    pub(super) fn link_shared_label_op(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: Option<&LabelId>,
    ) -> Result<SharedLabel> {
        let shared = self.shared(id)?;
        self.account(account)?;
        let label = match label {
            Some(label) => self.label(account, label)?.id,
            None => self.find_or_create_label(account, &shared.name)?,
        };
        self.store.link_shared_label(id, account, &label)?;
        self.shared_changed(Some(id));
        self.shared(id)
    }

    pub(super) fn unlink_shared_label_op(
        &self,
        id: SharedLabelId,
        account: AccountId,
    ) -> Result<SharedLabel> {
        self.shared(id)?;
        if self.store.unlink_shared_label(id, account)? {
            self.shared_changed(Some(id));
        }
        self.shared(id)
    }

    pub(super) fn update_shared_label_op(
        &self,
        id: SharedLabelId,
        spec: &SharedLabelSpec,
        push_color_to_gmail: bool,
    ) -> Result<SharedLabel> {
        let current = self.shared(id)?;
        let name = validate_label_name(&spec.name)?;
        let color = normalized_color(spec.color.as_ref())?;
        self.store.update_shared_label(&SharedLabel {
            name: name.clone(),
            color: color.clone(),
            ..current.clone()
        })?;
        if name != current.name {
            for link in &current.links {
                match self.rename_label_op(link.account_id, &link.label_id, &name) {
                    // The name is taken in that account (or the label is
                    // gone): it keeps its name and stays linked.
                    Ok(_) | Err(Error::Invalid(_) | Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if push_color_to_gmail
            && let Some(gmail) = color.as_ref().and_then(|c| gmail_label_color(c).ok())
        {
            for link in &current.links {
                match self.set_label_color_op(
                    link.account_id,
                    &link.label_id,
                    Some(&gmail),
                    ColorTarget::Gmail,
                ) {
                    Ok(_) | Err(Error::Invalid(_) | Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.shared_changed(Some(id));
        self.shared(id)
    }

    pub(super) fn reorder_shared_labels_op(&self, order: &[SharedLabelId]) -> Result<()> {
        let current = self.store.list_shared_labels()?;
        let mut arranged: Vec<&SharedLabel> = Vec::with_capacity(current.len());
        for id in order {
            if let Some(label) = current.iter().find(|s| s.id == *id)
                && !arranged.iter().any(|s| s.id == *id)
            {
                arranged.push(label);
            }
        }
        for label in &current {
            if !arranged.iter().any(|s| s.id == label.id) {
                arranged.push(label);
            }
        }
        for (position, label) in arranged.into_iter().enumerate() {
            self.store.update_shared_label(&SharedLabel {
                position: position as u32,
                ..label.clone()
            })?;
        }
        self.shared_changed(None);
        Ok(())
    }

    pub(super) fn delete_shared_label_op(
        &self,
        id: SharedLabelId,
        delete_gmail_labels: bool,
    ) -> Result<()> {
        let Some(shared) = self.store.get_shared_label(id)? else {
            return Ok(());
        };
        self.store.delete_shared_label(id)?;
        if delete_gmail_labels {
            for link in &shared.links {
                self.delete_label_op(link.account_id, &link.label_id)?;
            }
        }
        self.shared_changed(Some(id));
        Ok(())
    }

    pub(super) fn accept_shared_label_suggestion_op(
        &self,
        suggestion: &SharedLabelSuggestion,
    ) -> Result<SharedLabel> {
        // Check the members before creating anything.
        let mut members: Vec<Label> = Vec::new();
        for member in &suggestion.members {
            members.push(self.label(member.account_id, &member.label_id)?);
        }
        let id = match suggestion.existing {
            Some(id) => self.shared(id)?.id,
            None => {
                let all = self.store.list_shared_labels()?;
                match all
                    .iter()
                    .find(|s| label_names_match(&s.name, &suggestion.name))
                {
                    Some(existing) => existing.id,
                    None => {
                        self.store
                            .create_shared_label(&SharedLabelSpec {
                                name: suggestion.name.clone(),
                                color: members.iter().find_map(|l| l.effective_color().cloned()),
                            })?
                            .id
                    }
                }
            }
        };
        for member in &members {
            self.store
                .link_shared_label(id, member.account_id, &member.id)?;
        }
        self.shared_changed(Some(id));
        self.shared(id)
    }

    /// `MailAction::ModifySharedLabels` as one `ModifyLabels` per account,
    /// linking accounts that do not participate yet ("created on first use").
    pub(super) fn shared_label_actions(
        &self,
        threads: &[ThreadKey],
        add: &[SharedLabelId],
        remove: &[SharedLabelId],
    ) -> Result<Vec<MailAction>> {
        let mut by_account: BTreeMap<AccountId, Vec<ThreadKey>> = BTreeMap::new();
        for key in threads {
            let keys = by_account.entry(key.account_id).or_default();
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        let mut actions = Vec::new();
        for (account, keys) in by_account {
            let mut shared = self.store.list_shared_labels()?;
            let mut resolved = resolve_shared_delta(&shared, account, add, remove);
            if !resolved.unlinked.is_empty() {
                for id in &resolved.unlinked {
                    if let Some(label) = shared.iter().find(|s| s.id == *id) {
                        self.link_by_name(label, account)?;
                        self.shared_changed(Some(*id));
                    }
                }
                shared = self.store.list_shared_labels()?;
                resolved = resolve_shared_delta(&shared, account, add, remove);
            }
            if !resolved.delta.is_empty() {
                actions.push(MailAction::ModifyLabels {
                    threads: keys,
                    delta: LabelDelta {
                        add: resolved.delta.add,
                        remove: resolved.delta.remove,
                    },
                });
            }
        }
        Ok(actions)
    }

    /// `action` with label ids that Gmail has since replaced brought up to
    /// date for `account`.
    pub(super) fn resolve_label_ids(&self, account: AccountId, action: &MailAction) -> MailAction {
        let aliases = self.label_aliases.lock();
        if aliases.is_empty() {
            return action.clone();
        }
        let current = |id: &LabelId| {
            aliases
                .get(&(account, id.clone()))
                .cloned()
                .unwrap_or_else(|| id.clone())
        };
        match action {
            MailAction::ModifyLabels { threads, delta } => MailAction::ModifyLabels {
                threads: threads.clone(),
                delta: LabelDelta {
                    add: delta.add.iter().map(&current).collect(),
                    remove: delta.remove.iter().map(&current).collect(),
                },
            },
            MailAction::Move { threads, from, to } => MailAction::Move {
                threads: threads.clone(),
                from: from.as_ref().map(&current),
                to: current(to),
            },
            other => other.clone(),
        }
    }

    pub(super) fn empty_receipt(action: &MailAction) -> ActionReceipt {
        ActionReceipt {
            description: action.describe().to_owned(),
            affected: 0,
            undo: Vec::new(),
        }
    }
}
