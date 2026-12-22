//! Channels of the demo provider, kept in memory with the same rules as the
//! SQLite store (`rumomail_store::channels`). Nothing sorts mail here.

use super::{Data, DemoProvider, thread_in_label, thread_unread_in_label};
use rumomail_core::channels::{Channel, ChannelSpec, FiledBy, STARTERS, normalize_name};
use rumomail_core::query::AccountScope;
use rumomail_core::store::ChangeSet;
use rumomail_core::{ChannelId, Error, Result, ThreadKey, system_labels};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Channels {
    list: Vec<Channel>,
    pub(super) filed: HashMap<ThreadKey, (ChannelId, FiledBy)>,
}

impl Data {
    fn add_channel(&mut self, name: &str, description: &str) -> Channel {
        let list = &mut self.channels.list;
        let channel = Channel {
            id: ChannelId(list.iter().map(|c| c.id.0).max().unwrap_or(0) + 1),
            name: name.to_owned(),
            description: description.to_owned(),
            learned: String::new(),
            fallback: list.is_empty(),
            threads_total: 0,
            threads_unread: 0,
        };
        list.push(channel.clone());
        channel
    }

    fn checked(&self, spec: &ChannelSpec, own: Option<ChannelId>) -> Result<String> {
        let name = normalize_name(&spec.name)
            .ok_or_else(|| Error::Invalid("A channel needs a name.".into()))?;
        let mut others = self.channels.list.iter().filter(|c| Some(c.id) != own);
        if others.any(|c| c.name == name) {
            return Err(Error::Invalid(format!("#{name} already exists.")));
        }
        Ok(name)
    }
}

impl DemoProvider {
    pub(super) fn channels_in(&self, scope: AccountScope) -> Vec<Channel> {
        let data = self.inner.data.lock();
        let mut list = data.channels.list.clone();
        for channel in &mut list {
            for thread in &data.threads {
                let key = &thread.summary.key;
                if scope.includes(key.account_id)
                    && data
                        .channels
                        .filed
                        .get(key)
                        .is_some_and(|f| f.0 == channel.id)
                    && thread_in_label(thread, system_labels::INBOX)
                {
                    channel.threads_total += 1;
                    channel.threads_unread +=
                        u32::from(thread_unread_in_label(thread, system_labels::INBOX));
                }
            }
        }
        list
    }

    pub(super) fn start_channels(&self) -> bool {
        let mut data = self.inner.data.lock();
        let empty = data.channels.list.is_empty();
        if empty {
            for (name, description) in STARTERS {
                data.add_channel(name, description);
            }
        }
        empty
    }

    pub(super) fn new_channel(&self, spec: &ChannelSpec) -> Result<Channel> {
        self.start_channels();
        let mut data = self.inner.data.lock();
        let name = data.checked(spec, None)?;
        Ok(data.add_channel(&name, spec.description.trim()))
    }

    pub(super) fn edit_channel(&self, id: ChannelId, spec: &ChannelSpec) -> Result<Channel> {
        let mut data = self.inner.data.lock();
        let name = data.checked(spec, Some(id))?;
        let channel = data
            .channels
            .list
            .iter_mut()
            .find(|c| c.id == id)
            .ok_or_else(|| Error::not_found(format!("channel {id}")))?;
        if channel.fallback && channel.name != name {
            return Err(Error::Invalid(format!(
                "{} cannot be renamed.",
                channel.title()
            )));
        }
        channel.name = name;
        channel.description = spec.description.trim().to_owned();
        Ok(channel.clone())
    }

    pub(super) fn remove_channel(&self, id: ChannelId) -> Vec<ChangeSet> {
        {
            let mut data = self.inner.data.lock();
            data.channels.list.retain(|c| c.id != id || c.fallback);
        }
        self.unfile(|filed| filed.0 == id)
    }

    pub(super) fn unfile(&self, which: impl Fn(&(ChannelId, FiledBy)) -> bool) -> Vec<ChangeSet> {
        let mut data = self.inner.data.lock();
        let held: Vec<ThreadKey> = data
            .channels
            .filed
            .iter()
            .filter(|(_, filed)| which(filed))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &held {
            data.channels.filed.remove(key);
        }
        changes(held)
    }

    pub(super) fn file(&self, threads: &[(ThreadKey, ChannelId)], by: FiledBy) -> Vec<ChangeSet> {
        let mut data = self.inner.data.lock();
        let mut moved = Vec::new();
        for (key, channel) in threads {
            if by == FiledBy::User || !data.channels.filed.contains_key(key) {
                data.channels.filed.insert(key.clone(), (*channel, by));
                moved.push(key.clone());
            }
        }
        changes(moved)
    }
}

fn changes(threads: Vec<ThreadKey>) -> Vec<ChangeSet> {
    let mut out: Vec<ChangeSet> = Vec::new();
    for key in threads {
        let ix = out.iter().position(|c| c.account_id == key.account_id);
        let ix = ix.unwrap_or_else(|| {
            out.push(ChangeSet::empty(key.account_id));
            out.len() - 1
        });
        out[ix].threads_changed.push(key.thread_id);
    }
    out
}
