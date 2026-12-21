//! The contacts CRM of the demo provider, kept in memory: records, tags,
//! aliases and hidden suggestions, with the same rules as the SQLite store
//! (`rumomail_store::contacts`). Statistics are computed naively from the
//! demo threads.

use super::{Data, DemoProvider};
use rumomail_core::contacts::{
    Contact, ContactAttachment, ContactMeta, ContactQuery, ContactStats, CrmEntry, PeopleKind,
    PersonContext, ReplySample, normalize_email, person_contexts, reply_medians, sort_crm,
};
use rumomail_core::model::{Address, Message, system_labels};
use rumomail_core::query::AccountScope;
use rumomail_core::{Error, Result, Timestamp};
use std::collections::{BTreeSet, HashMap, HashSet};

/// CRM state next to the provider's mail.
#[derive(Default)]
pub(super) struct Crm {
    /// By primary address.
    metas: HashMap<String, ContactMeta>,
    /// Alias -> primary.
    aliases: HashMap<String, String>,
    /// Addresses hidden from composer suggestions (per address).
    hidden: HashSet<String>,
}

impl Crm {
    fn primary(&self, email: &str) -> String {
        let email = normalize_email(email);
        self.aliases.get(&email).cloned().unwrap_or(email)
    }

    fn emails_of(&self, email: &str) -> Vec<String> {
        let primary = self.primary(email);
        let mut aliases: Vec<String> = self
            .aliases
            .iter()
            .filter(|(_, p)| **p == primary)
            .map(|(a, _)| a.clone())
            .collect();
        aliases.sort();
        let mut out = vec![primary];
        out.extend(aliases);
        out
    }

    fn put(&mut self, meta: &ContactMeta) -> Result<ContactMeta> {
        let mut meta = meta.clone().sanitized();
        if meta.email.is_empty() {
            return Err(Error::Invalid("A contact needs an e-mail address.".into()));
        }
        meta.email = self.primary(&meta.email);
        let now = Timestamp::now();
        meta.created_at = match self.metas.get(&meta.email) {
            Some(old) => old.created_at,
            None if meta.created_at == Timestamp::ZERO => now,
            None => meta.created_at,
        };
        meta.updated_at = now.max(meta.created_at);
        if meta.hide_from_suggestions {
            self.hidden.insert(meta.email.clone());
        } else {
            self.hidden.remove(&meta.email);
        }
        let mut data = meta.clone();
        data.hide_from_suggestions = false;
        if data.is_empty() {
            self.metas.remove(&meta.email);
        } else {
            self.metas.insert(meta.email.clone(), data);
        }
        Ok(meta)
    }

    /// The user's display name for the person `email` belongs to.
    pub(super) fn display_name(&self, email: &str) -> Option<&str> {
        self.metas
            .get(&self.primary(email))
            .and_then(|m| m.display_name.as_deref())
    }

    /// The record of exactly `primary`, with its hidden flag.
    fn get(&self, primary: &str) -> Option<ContactMeta> {
        let hidden = self.hidden.contains(primary);
        match self.metas.get(primary) {
            Some(meta) => Some(ContactMeta {
                hide_from_suggestions: hidden,
                ..meta.clone()
            }),
            None => hidden.then(|| ContactMeta {
                hide_from_suggestions: true,
                ..ContactMeta::new(primary, Timestamp::ZERO)
            }),
        }
    }
}

/// One message of the correspondence with a person.
struct Exchange<'a> {
    message: &'a Message,
    /// `Some(true)`: the user wrote to them; `Some(false)`: from them;
    /// `None`: they were only copied.
    from_me: Option<bool>,
}

impl Data {
    /// Every address of the user: the accounts and their identities.
    fn own_addresses(&self) -> Vec<String> {
        self.accounts
            .iter()
            .map(|a| normalize_email(&a.email))
            .chain(self.identities.iter().map(|i| normalize_email(&i.email)))
            .collect()
    }

    /// Messages of the scope that `emails` sent or received (Trash, Spam
    /// and drafts left out), oldest first.
    fn exchanges(&self, scope: AccountScope, emails: &[String]) -> Vec<Exchange<'_>> {
        let own = self.own_addresses();
        let is = |a: &Address| emails.contains(&normalize_email(&a.email));
        let mut out: Vec<Exchange<'_>> = Vec::new();
        for thread in &self.threads {
            if !scope.includes(thread.summary.key.account_id) {
                continue;
            }
            for (message, _) in &thread.messages {
                if message.has_label(system_labels::TRASH)
                    || message.has_label(system_labels::SPAM)
                    || message.has_label(system_labels::DRAFT)
                {
                    continue;
                }
                let from_them = is(&message.from);
                let to_them = message
                    .to
                    .iter()
                    .chain(&message.cc)
                    .chain(&message.bcc)
                    .any(is);
                if !from_them && !to_them {
                    continue;
                }
                let mine = own.contains(&normalize_email(&message.from.email));
                let from_me = if mine && to_them {
                    Some(true)
                } else if !mine && from_them {
                    Some(false)
                } else {
                    None
                };
                out.push(Exchange { message, from_me });
            }
        }
        out.sort_by_key(|e| e.message.date);
        out
    }
}

impl DemoProvider {
    pub(super) fn crm_get_meta(&self, email: &str) -> Option<ContactMeta> {
        let data = self.inner.data.lock();
        data.crm.get(&data.crm.primary(email))
    }

    pub(super) fn crm_put_meta(&self, meta: &ContactMeta) -> Result<ContactMeta> {
        self.inner.data.lock().crm.put(meta)
    }

    pub(super) fn crm_delete_meta(&self, email: &str) -> bool {
        let mut data = self.inner.data.lock();
        let primary = data.crm.primary(email);
        data.crm.metas.remove(&primary).is_some()
    }

    pub(super) fn crm_tags(&self) -> Vec<(String, u32)> {
        let data = self.inner.data.lock();
        let mut counts: Vec<(String, u32)> = Vec::new();
        for tag in data.crm.metas.values().flat_map(|m| &m.tags) {
            match counts
                .iter_mut()
                .find(|(t, _)| t.to_lowercase() == tag.to_lowercase())
            {
                Some((_, n)) => *n += 1,
                None => counts.push((tag.clone(), 1)),
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts
    }

    /// Per address, like the SQLite store: aliases are not resolved.
    pub(super) fn crm_set_hidden(&self, email: &str, hidden: bool) -> Result<bool> {
        let email = normalize_email(email);
        if email.is_empty() {
            return Err(Error::Invalid("A contact needs an e-mail address.".into()));
        }
        let mut data = self.inner.data.lock();
        Ok(if hidden {
            data.crm.hidden.insert(email)
        } else {
            data.crm.hidden.remove(&email)
        })
    }

    /// Whether composer suggestions leave exactly `email` out.
    pub(super) fn crm_hidden(&self, email: &str) -> bool {
        self.inner
            .data
            .lock()
            .crm
            .hidden
            .contains(&normalize_email(email))
    }

    pub(super) fn crm_merge(&self, primary: &str, alias: &str) -> Result<()> {
        let invalid = |m: String| Err(Error::Invalid(m));
        let primary = normalize_email(primary);
        let alias = normalize_email(alias);
        if primary.is_empty() || alias.is_empty() {
            return invalid("Choose two addresses to merge.".into());
        }
        if primary == alias {
            return invalid("A contact cannot be merged with itself.".into());
        }
        let vip_alias = self.r3_vips().contains(&alias);
        {
            let mut data = self.inner.data.lock();
            let crm = &mut data.crm;
            let owner_of_primary = crm.primary(&primary);
            if owner_of_primary != primary {
                return invalid(format!(
                    "{primary} is already an address of {owner_of_primary}; merge into {owner_of_primary} instead."
                ));
            }
            let owner = crm.primary(&alias);
            if owner == primary {
                return Ok(());
            }
            if owner != alias {
                return invalid(format!(
                    "{alias} is already an address of {owner}; unmerge it first."
                ));
            }
            let merged = crm.metas.get(&alias).cloned().map(|theirs| {
                crm.get(&primary)
                    .unwrap_or_else(|| ContactMeta::new(&primary, Timestamp::ZERO))
                    .merged_with(theirs)
            });
            if merged.as_ref().is_some_and(ContactMeta::exceeds_caps) {
                return invalid(format!(
                    "Merging would cut what you wrote about {alias} and {primary} (too many notes, \
                     tags or fields for one contact). Shorten one of them first."
                ));
            }
            for target in crm.aliases.values_mut() {
                if *target == alias {
                    *target = primary.clone();
                }
            }
            crm.aliases.insert(alias.clone(), primary.clone());
            if let Some(merged) = merged {
                crm.metas.remove(&alias);
                crm.put(&merged)?;
            }
        }
        if vip_alias {
            self.r3_set_vip(&primary, true)?;
            // The flag lives on the primary only.
            self.r3_set_vip(&alias, false)?;
        }
        Ok(())
    }

    pub(super) fn crm_unmerge(&self, alias: &str) -> bool {
        self.inner
            .data
            .lock()
            .crm
            .aliases
            .remove(&normalize_email(alias))
            .is_some()
    }

    pub(super) fn crm_emails(&self, email: &str) -> Vec<String> {
        self.inner.data.lock().crm.emails_of(email)
    }

    /// The primary address a VIP flag goes to.
    pub(super) fn crm_primary(&self, email: &str) -> String {
        self.inner.data.lock().crm.primary(email)
    }

    pub(super) fn crm_list(&self, query: &ContactQuery) -> Vec<CrmEntry> {
        let vips: HashSet<String> = self.r3_vips().into_iter().collect();
        let data = self.inner.data.lock();
        let crm = &data.crm;
        let mut people: HashMap<String, Contact> = HashMap::new();
        for c in data.contacts(query.scope) {
            let primary = crm.primary(&c.email);
            let is_primary = primary == c.email;
            let entry = people.entry(primary.clone()).or_insert_with(|| Contact {
                email: primary.clone(),
                ..Default::default()
            });
            entry.sent_count += c.sent_count;
            entry.received_count += c.received_count;
            entry.last_seen = entry.last_seen.max(c.last_seen);
            entry.accounts.extend(c.accounts.iter().copied());
            if c.name.is_some() && (is_primary || entry.name.is_none()) {
                entry.name = c.name;
            }
        }
        for email in crm.metas.keys() {
            people.entry(email.clone()).or_insert_with(|| Contact {
                email: email.clone(),
                ..Default::default()
            });
        }
        let mut filter_by = query.filter_by.clone();
        if query.include_automated && filter_by.kind == PeopleKind::People {
            filter_by.kind = PeopleKind::All;
        }
        let needle = query.filter.trim().to_lowercase();
        let words = |text: &str| {
            text.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.starts_with(&needle))
        };
        let mut entries: Vec<CrmEntry> = people
            .into_iter()
            .map(|(email, mut contact)| {
                contact.accounts.sort();
                contact.accounts.dedup();
                contact.vip = vips.contains(&email);
                let meta = crm.metas.get(&email);
                let hidden = crm.hidden.contains(&email);
                let aliases = crm.emails_of(&email).split_off(1);
                CrmEntry {
                    display_name: meta.and_then(|m| m.display_name.clone()),
                    company: meta.and_then(|m| m.company.clone()),
                    title: meta.and_then(|m| m.title.clone()),
                    tags: meta.map(|m| m.tags.clone()).unwrap_or_default(),
                    has_notes: meta.is_some_and(|m| !m.notes.trim().is_empty()),
                    hide_from_suggestions: hidden,
                    aliases,
                    contact,
                }
            })
            .filter(|e| {
                needle.is_empty()
                    || e.contact.email.contains(&needle)
                    || e.contact.name.as_deref().is_some_and(words)
                    || e.display_name.as_deref().is_some_and(words)
                    || e.company.as_deref().is_some_and(words)
                    || e.tags.iter().any(|t| words(t))
            })
            .filter(|e| filter_by.matches(e))
            .collect();
        sort_crm(&mut entries, query.order, Timestamp::now());
        entries
            .into_iter()
            .skip(query.offset as usize)
            .take(query.limit.clamp(1, 500) as usize)
            .collect()
    }

    pub(super) fn crm_stats(&self, scope: AccountScope, email: &str) -> ContactStats {
        let data = self.inner.data.lock();
        let emails = data.crm.emails_of(email);
        let mut stats = ContactStats {
            emails: emails.clone(),
            ..Default::default()
        };
        let mut threads = BTreeSet::new();
        let mut samples = Vec::new();
        for e in data.exchanges(scope, &emails) {
            let m = e.message;
            threads.insert((m.account_id, m.thread_id.clone()));
            stats.first_contact = Some(stats.first_contact.map_or(m.date, |d| d.min(m.date)));
            let Some(from_me) = e.from_me else {
                continue;
            };
            let files = m.attachments.iter().filter(|a| !a.inline);
            if from_me {
                stats.sent_messages += 1;
                stats.last_sent = Some(stats.last_sent.map_or(m.date, |d| d.max(m.date)));
                for file in files {
                    stats.attachments_sent += 1;
                    stats.attachments_sent_bytes += file.size;
                }
            } else {
                stats.received_messages += 1;
                stats.last_received = Some(stats.last_received.map_or(m.date, |d| d.max(m.date)));
                for file in files {
                    stats.attachments_received += 1;
                    stats.attachments_received_bytes += file.size;
                }
            }
            samples.push(ReplySample {
                date: m.date,
                from_me,
                message_id: m.rfc822_message_id.clone(),
                in_reply_to: m.in_reply_to.clone(),
            });
        }
        stats.threads = threads.len() as u32;
        (stats.their_reply_secs, stats.my_reply_secs) = reply_medians(&samples);
        stats
    }

    pub(super) fn crm_attachments(
        &self,
        scope: AccountScope,
        email: &str,
        limit: u32,
    ) -> Vec<ContactAttachment> {
        let data = self.inner.data.lock();
        let emails = data.crm.emails_of(email);
        let mut out: Vec<ContactAttachment> = Vec::new();
        for e in data.exchanges(scope, &emails).iter().rev() {
            if e.from_me != Some(false) {
                continue;
            }
            for file in e.message.attachments.iter().filter(|a| !a.inline) {
                out.push(ContactAttachment {
                    account_id: e.message.account_id,
                    thread_id: e.message.thread_id.clone(),
                    message_id: e.message.id.clone(),
                    filename: file.filename.clone(),
                    mime_type: file.mime_type.clone(),
                    size: file.size,
                    date: e.message.date,
                });
            }
        }
        out.truncate(limit as usize);
        out
    }

    pub(super) fn crm_people_context(
        &self,
        emails: &[String],
        budget: usize,
    ) -> Vec<PersonContext> {
        let data = self.inner.data.lock();
        let mut seen = HashSet::new();
        let metas: Vec<ContactMeta> = emails
            .iter()
            .map(|e| data.crm.primary(e))
            .filter(|p| seen.insert(p.clone()))
            .filter_map(|p| data.crm.metas.get(&p).cloned())
            .collect();
        person_contexts(&metas, budget)
    }
}
