//! The right-click menu of a person, the same wherever one is shown: a
//! composer suggestion or recipient chip, a row of the Contacts list.
//! (A conversation row's own menu has "Contact Details…" for its sender.)
//!
//! | Item | Effect |
//! |------|--------|
//! | Contact Details… `⌘⇧I` | the contact sheet (`ui::contact_sheet`) |
//! | Add Note… | the sheet, in its quick-note field |
//! | Show Conversations | every conversation with them (not from the composer) |
//! | Make VIP / Remove VIP | `MailViews::set_vip` |
//! | Hide from Suggestions / Show in Suggestions | this address only |
//! | Merge with… | the sheet, in its merge field |
//! | Copy Address | |
//! | Remove | a recipient chip only |

use crate::state::AppState;
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{ContextMenu, IconName, MenuItem};
use crate::ui::contact_sheet::{self, Start};
use crate::ui::thread_list::views::{self, MailViews};
use gpui::{App, AppContext as _, ClipboardItem, Window};
use std::rc::Rc;

/// Something to run after a menu choice (with the window, like a menu
/// item's own handler).
pub type Then = Rc<dyn Fn(&mut Window, &mut App)>;

/// The person a menu is about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Person {
    pub email: String,
    /// The name to show while their record loads.
    pub name: String,
    pub vip: bool,
    /// This address is hidden from composer suggestions.
    pub hidden: bool,
}

/// What a surface adds to (or leaves out of) the menu.
#[derive(Clone, Default)]
pub struct Options {
    /// "Show Conversations": false where the list cannot be seen (the
    /// composer covers it).
    pub conversations: bool,
    /// After "Hide from Suggestions" took effect (the recipient field looks
    /// its suggestions up again).
    pub after_hide: Option<Then>,
    /// "Remove" (a recipient chip).
    pub remove: Option<Then>,
}

/// The keys shown for "Contact Details…".
fn details_keys() -> Option<String> {
    crate::keymap::display_keys_for(gpui::Action::name(&crate::keymap::ContactDetails))
}

/// Fill `menu` with the person's items.
pub fn items(menu: ContextMenu, person: Person, options: Options) -> ContextMenu {
    let open_with = |start: Start| {
        let (email, name) = (person.email.clone(), person.name.clone());
        move |window: &mut Window, cx: &mut App| {
            contact_sheet::open(&email, Some(&name), start, window, cx);
        }
    };
    let mut details = MenuItem::new("Contact Details…")
        .icon(IconName::User)
        .on_select(open_with(Start::Details));
    if let Some(keys) = details_keys() {
        details = details.keys(keys);
    }
    let mut menu = menu.item(details).item(
        MenuItem::new("Add Note…")
            .icon(IconName::File)
            .on_select(open_with(Start::Note)),
    );
    if options.conversations {
        let (email, name) = (person.email.clone(), person.name.clone());
        menu = menu.item(
            MenuItem::new("Show Conversations")
                .icon(IconName::Mail)
                .on_select(move |_, cx| {
                    MailViews::leave(cx);
                    views::open_contact(&AppState::mailbox(cx), &email, Some(&name), cx);
                }),
        );
    }
    let (vip_email, vip_name, vip) = (person.email.clone(), person.name.clone(), person.vip);
    let (hide_email, hidden) = (person.email.clone(), person.hidden);
    let after_hide = options.after_hide.clone();
    menu = menu
        .separator()
        .item(
            MenuItem::new(if vip { "Remove VIP" } else { "Make VIP" })
                .icon(if vip {
                    IconName::Star
                } else {
                    IconName::StarFilled
                })
                .on_select(move |_, cx| {
                    MailViews::global(cx).update(cx, |views, cx| {
                        views.set_vip(&vip_email, &vip_name, !vip, cx);
                    });
                }),
        )
        .item(
            MenuItem::new(if hidden {
                "Show in Suggestions"
            } else {
                "Hide from Suggestions"
            })
            .icon(IconName::Close)
            .on_select(move |window, cx| {
                set_hidden(&hide_email, !hidden, after_hide.clone(), window, cx);
            }),
        )
        .item(
            MenuItem::new("Merge with…")
                .icon(IconName::Layers)
                .on_select(open_with(Start::Merge)),
        )
        .separator();
    let copy = person.email.clone();
    menu = menu.item(
        MenuItem::new("Copy Address")
            .icon(IconName::Copy)
            .on_select(move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                toast::show(Toast::copied("Address copied"), cx);
            }),
    );
    if let Some(remove) = options.remove {
        menu = menu.item(
            MenuItem::new("Remove")
                .icon(IconName::Close)
                .danger()
                .on_select(move |window, cx| remove(window, cx)),
        );
    }
    menu
}

/// Hide `email` from composer suggestions (or show it again), off the UI
/// thread, then say so and run `then`.
pub fn set_hidden(
    email: &str,
    hidden: bool,
    then: Option<Then>,
    window: &mut Window,
    cx: &mut App,
) {
    let service = AppState::service(cx);
    let email = email.to_owned();
    window
        .spawn(cx, async move |cx| {
            let address = email.clone();
            let result = cx
                .background_spawn(async move { service.set_suggestions_hidden(&address, hidden) })
                .await;
            cx.update(|window, cx| {
                let message = match result {
                    Ok(_) if hidden => {
                        Toast::new(format!("{email} won't be suggested in To, Cc or Bcc"))
                    }
                    Ok(_) => Toast::new(format!("{email} is suggested again")),
                    Err(error) => Toast::error(format!("Could not change suggestions: {error}")),
                };
                toast::show(message, cx);
                if let Some(then) = then {
                    then(window, cx);
                }
            })
            .ok();
        })
        .detach();
}
