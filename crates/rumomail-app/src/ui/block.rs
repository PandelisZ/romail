//! "Block sender" (`B`): block the sender of a conversation without a
//! question, in one step that `z` (or the toast's Undo) reverses.
//!
//! Blocking is [`MailService::block_contact`]: the rule (and the Gmail
//! filter where there is one) that sends new mail from the address to
//! Trash, plus the address's Inbox conversations moved to Trash. The
//! reader blocks the sender of the message it shows; the list (and any
//! pane that leaves the action to the shell) the sender of each checked
//! conversation, else the one under the cursor.

use crate::state::Mailbox;
use crate::ui::components::IconName;
use crate::ui::components::toast::{self, Toast};
use crate::ui::thread_list::views::block_toast_text;
use gpui::{App, AppContext as _, Entity};
use rumomail_core::service::{ContactBlock, MailService};
use rumomail_core::{AccountId, ThreadKey, ThreadSummary};

/// One address to block, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sender {
    /// Lower-case address.
    pub email: String,
    /// How the toast names them.
    pub who: String,
    pub accounts: Vec<AccountId>,
}

/// Block each of `senders` (no question asked), push one Undo for all of
/// them and say what happened in a toast with Undo.
pub fn block_senders(mailbox: &Entity<Mailbox>, senders: Vec<Sender>, cx: &mut App) {
    if senders.is_empty() {
        return;
    }
    let service = mailbox.read(cx).service();
    let mailbox = mailbox.clone();
    cx.spawn(async move |cx| {
        let results = cx
            .background_spawn(async move { block_all(service.as_ref(), senders) })
            .await;
        cx.update(|cx| finish(&mailbox, results, cx));
    })
    .detach();
}

/// Block the sender of each conversation in `keys`: the newest participant
/// who is not the account itself, in that conversation's account.
pub fn block_senders_of(mailbox: &Entity<Mailbox>, keys: Vec<ThreadKey>, cx: &mut App) {
    if keys.is_empty() {
        toast::show(Toast::new("Select a conversation first"), cx);
        return;
    }
    let (store, service, own) = {
        let mailbox = mailbox.read(cx);
        let own: Vec<(AccountId, String)> = mailbox
            .accounts()
            .iter()
            .map(|account| (account.id, account.email.clone()))
            .collect();
        (mailbox.store(), mailbox.service(), own)
    };
    let mailbox = mailbox.clone();
    cx.spawn(async move |cx| {
        let results = cx
            .background_spawn(async move {
                let summaries = store.get_thread_summaries(&keys)?;
                let senders = senders_of(&summaries, &own);
                if senders.is_empty() {
                    return Ok(None);
                }
                Ok::<_, rumomail_core::Error>(Some(block_all(service.as_ref(), senders)))
            })
            .await;
        cx.update(|cx| match results {
            Ok(Some(results)) => finish(&mailbox, results, cx),
            Ok(None) => {
                toast::show(
                    Toast::new("Every message here is yours: there is nobody to block"),
                    cx,
                );
            }
            Err(error) => {
                toast::show(Toast::error(format!("Could not block: {error}")), cx);
            }
        });
    })
    .detach();
}

/// The sender of each conversation, one entry per address with every
/// account it is blocked in. The newest participant who is not the
/// account's own address; nobody for a conversation of the user's own.
pub fn senders_of(summaries: &[ThreadSummary], own: &[(AccountId, String)]) -> Vec<Sender> {
    let mut senders: Vec<Sender> = Vec::new();
    for summary in summaries {
        let account = summary.key.account_id;
        let me = own
            .iter()
            .find(|(id, _)| *id == account)
            .map(|(_, email)| email.as_str());
        let Some(sender) = summary
            .participants
            .iter()
            .rev()
            .find(|p| !p.email.trim().is_empty() && !me.is_some_and(|me| p.same_mailbox(me)))
        else {
            continue;
        };
        let email = sender.email.trim().to_ascii_lowercase();
        match senders.iter_mut().find(|s| s.email == email) {
            Some(known) if !known.accounts.contains(&account) => known.accounts.push(account),
            Some(_) => {}
            None => senders.push(Sender {
                email,
                who: sender.display().to_owned(),
                accounts: vec![account],
            }),
        }
    }
    senders
}

type Outcome = (Sender, rumomail_core::Result<ContactBlock>);

fn block_all(service: &dyn MailService, senders: Vec<Sender>) -> Vec<Outcome> {
    senders
        .into_iter()
        .map(|sender| {
            let result = service.block_contact(&sender.email, &sender.accounts);
            (sender, result)
        })
        .collect()
}

fn finish(mailbox: &Entity<Mailbox>, results: Vec<Outcome>, cx: &mut App) {
    let mut done: Vec<(String, ContactBlock)> = Vec::new();
    let mut failed: Option<String> = None;
    for (sender, result) in results {
        match result {
            Ok(block) => done.push((sender.who, block)),
            Err(error) => {
                failed.get_or_insert_with(|| format!("Could not block {}: {error}", sender.who));
            }
        }
    }
    if done.is_empty() {
        if let Some(message) = failed {
            toast::show(Toast::error(message), cx);
        }
        return;
    }
    let mut message = match done.as_slice() {
        [(who, block)] => block_toast_text(who, block),
        blocks => {
            let moved: usize = blocks.iter().map(|(_, b)| b.trashed_count()).sum();
            let mut text = format!("Blocked {} senders", blocks.len());
            match moved {
                0 => {}
                1 => text.push_str(": 1 conversation moved to Trash"),
                n => text.push_str(&format!(": {n} conversations moved to Trash")),
            }
            text
        }
    };
    if let Some(failed) = failed {
        message.push_str(&format!(". {failed}"));
    }
    let blocks: Vec<ContactBlock> = done
        .into_iter()
        .map(|(_, block)| block)
        .filter(|block| !block.blocked.is_empty() || block.trashed.is_some())
        .collect();
    let undoable = !blocks.is_empty();
    if undoable {
        mailbox.update(cx, |mailbox, _| mailbox.push_blocks_undo(blocks));
    }
    let toast = Toast::new(message).icon(IconName::Spam);
    toast::show(
        if undoable {
            toast.action("Undo", "z", Box::new(crate::keymap::Undo))
        } else {
            toast
        },
        cx,
    );
}
