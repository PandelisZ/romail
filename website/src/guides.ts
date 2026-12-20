import setup from "../../docs/screenshots/add-account.png";
import accounts from "../../docs/screenshots/settings-account-imap.png";
import search from "../../docs/screenshots/search.png";
import shortcuts from "../../docs/screenshots/settings-shortcuts-conflict.png";
import selection from "../../docs/screenshots/selection.png";
import snooze from "../../docs/screenshots/snooze.png";
import contacts from "../../docs/screenshots/contacts.png";
import code from "../../docs/screenshots/code-mail.png";
import later from "../../docs/screenshots/compose-rich-send-later.png";
import outbox from "../../docs/screenshots/outbox.png";
import canvas from "../../docs/screenshots/canvas-light.png";
import model from "../../docs/screenshots/model-picker.png";

export const guides = [
  {
    slug: "accounts",
    group: "Getting started",
    title: "Switch Gmail accounts",
    summary:
      "Press ⌘0 to see all your accounts together, or ⌘1 through ⌘9 to focus on one inbox.",
    image: accounts,
    alt: "Account settings with the Side project account selected, colour choices and Mail on this Mac.",
    heading: "Add a second inbox",
    steps: [
      "Press Command–comma to open Settings. Choose Accounts, then Add Account.",
      "Connect the second Gmail address using its own Google app password or your configured Google sign-in.",
      "Select the account in Settings. Give it a short name and a colour you’ll recognise in the combined inbox.",
      "Return to the sidebar and select All accounts. Press ⌘2 to check the second account on its own.",
    ],
    question: "How much mail is available offline?",
    answer:
      "Check Mail on this Mac for each account. Romail downloads the past year by default. Choose a longer range while online if you’ll need older messages on a flight.",
    related: "search",
  },
  {
    slug: "search",
    group: "Getting started",
    title: "Find mail and attachments",
    summary:
      "Press / to search mail stored on your Mac. When you’re online, Romail also asks Gmail for older matches.",
    image: search,
    alt: "Search suggestions for a Gmail query above matching conversations.",
    heading: "Find a file someone sent you",
    steps: [
      "Press ⌘0 to search across accounts, then / to focus the search field.",
      "Type from:sam has:attachment and press Return. Replace sam with the sender’s address to narrow the results.",
      "Add subject:budget to look for a budget file. Use J and K to move through matches and Return to open one.",
      "Press U to return to the results.",
    ],
    question: "How do I exclude a word?",
    answer:
      'Try "project plan" -draft to find the exact phrase while excluding messages containing the word draft. Add is:unread to see only unread matches.',
    related: "select",
  },
  {
    slug: "shortcuts",
    group: "Getting started",
    title: "Change keyboard shortcuts",
    summary:
      "Press ? to see the shortcuts in Romail. To change a key, open Settings with Command–comma and choose Shortcuts.",
    image: shortcuts,
    alt: "Shortcut settings showing the Next message binding and a warning about a key already in use.",
    heading: "Give an action a new key",
    steps: [
      "Find the action in Shortcuts. Try Next message if you’d like to change how you move down the list.",
      "Highlight the shortcut and press Return to start recording. Press the new keys, then Return to finish.",
      "If Romail shows a conflict, pick a different key or change the other action first.",
      "Choose Done and try the new shortcut in the message list. To restore the default, highlight the shortcut in Settings and press Backspace.",
    ],
    question: "What if I forget a shortcut?",
    answer:
      "Press ⌘K and type the action’s name. The command palette shows its shortcut and lets you run the action directly.",
    related: "select",
  },
  {
    slug: "select",
    group: "Managing your inbox",
    title: "Organise several threads at once",
    summary:
      "Press X on each conversation you want to include. You can then archive, label or move the whole selection in one step.",
    image: selection,
    alt: "Three selected conversations with Archive, Trash, Mark read, Label and Move actions.",
    heading: "Clear out a batch of receipts",
    steps: [
      "Press / and search for a sender or subject, such as subject:receipt.",
      "Move through the list with J and K. Press X to select a thread, or X again to remove it from the selection.",
      "Check the selection count. Press L to apply a label, V to move the conversations or E to archive them.",
    ],
    question: "Archived the wrong conversation?",
    answer:
      "Press Z immediately to undo the last archive. To find a conversation you archived earlier, search for the sender or subject.",
    related: "snooze",
  },
  {
    slug: "snooze",
    group: "Managing your inbox",
    title: "Snooze or mute a conversation",
    summary:
      "Use H to bring a thread back at a specific time. Use M to mute a conversation that keeps getting replies.",
    image: snooze,
    alt: "Snooze menu with return times over the selected conversation.",
    heading: "Bring a message back tomorrow",
    steps: [
      "Select the conversation in the message list and press H.",
      "Choose a time tomorrow from the snooze menu. The conversation leaves your inbox.",
      "Open Snoozed in the sidebar to find the thread before it returns.",
    ],
    question: "Why hasn’t a snoozed message returned?",
    answer:
      "Romail keeps the timer on your Mac. If the app was closed at the chosen time, open it again. The conversation returns when Romail runs at or after that time.",
    related: "send-later",
  },
  {
    slug: "notifications",
    group: "Managing your inbox",
    title: "Choose who gets your attention",
    summary:
      "Make a sender a VIP for new mail alerts. Use Settings → Notifications to set quiet hours and rules for accounts and labels.",
    image: contacts,
    alt: "Contacts view with the selected sender’s address, recent conversations and VIP control.",
    heading: "Get alerts for a particular sender",
    steps: [
      "Press G then C to open Contacts. Select the person whose messages you want to catch.",
      "Choose VIP on their contact card. Toggle it again to stop treating that sender as a VIP.",
      "Press Command–comma and open Notifications to review quiet hours and the number of alerts you allow per sync.",
    ],
    question: "Why were there no alerts after setup?",
    answer:
      "The first download stays quiet. Leave Romail running and check with a new message arriving in the inbox. If alerts still don’t appear, check Romail’s permission in macOS System Settings → Notifications.",
    related: "codes",
  },
  {
    slug: "codes",
    group: "Managing your inbox",
    title: "Copy a sign-in code",
    summary:
      "Romail copies a one-time code from incoming mail to your clipboard. Press ⌘⇧V in Romail to copy the last code again.",
    image: code,
    alt: "A verification email open in the reader with a confirmation that the one-time code was copied.",
    heading: "Use a code without retyping it",
    steps: [
      "Keep Romail running while you request a verification code by email.",
      "When the code appears at the top of your screen, return to the sign-in field and paste with ⌘V.",
      "If you copied something else, switch back to Romail and press Command–Shift–V. Return to the sign-in field and paste again.",
    ],
    question: "Why did the code disappear?",
    answer:
      "Romail clears the clipboard after a short time if it still contains the code. Copying it again won’t extend its lifetime. Request a fresh code if the service says it has expired.",
    related: "notifications",
  },
  {
    slug: "send-later",
    group: "Writing and sending",
    title: "Schedule an email for later",
    summary:
      "Press ⌘⇧Return in the composer to choose a delivery time. Keep Romail running and online for the message to leave on time.",
    image: later,
    alt: "Formatted email in the composer with the Send Later time picker open.",
    heading: "Write now and send tomorrow",
    steps: [
      "Press C for a new message or R to reply. Check the recipients and write your email.",
      "Press Command–Shift–Return and choose a time in Send Later. For immediate delivery, the shortcut is ⌘Return.",
      "Open Scheduled in the sidebar to check the message. Press Return on it to edit. Delivery pauses while you’re editing.",
    ],
    question: "How do I cancel a scheduled send?",
    answer:
      "Open the message in Scheduled and choose Don’t schedule to keep it as an unscheduled draft. Simply closing the editor restores the schedule. If Romail was closed when delivery was due, it will try when it runs again.",
    related: "outbox",
  },
  {
    slug: "outbox",
    group: "Writing and sending",
    title: "Fix a message stuck in Outbox",
    summary:
      "Press G then O to open Outbox. Select the message and read the error before you retry, especially if delivery is uncertain.",
    image: outbox,
    alt: "Outbox showing a rejected email and the Edit message, Try again and Discard controls.",
    heading: "Resolve a failed send",
    steps: [
      "Check Sent first if the message says it may have been sent. If it’s there, avoid sending a duplicate.",
      "If the server rejected a recipient, choose Edit message and correct the address. For a connection problem, reconnect first.",
      "Once you’re sure the original didn’t go through, use the retry control and check Sent. Choose Discard only if you want to abandon the failed item.",
    ],
    question: "Where’s the email I scheduled?",
    answer:
      "Check Scheduled for mail waiting for its delivery time. Leave the Mac awake with Romail online. Check Outbox if delivery fails.",
    related: "send-later",
  },
  {
    slug: "assistant",
    group: "Optional AI",
    title: "Set up the AI assistant",
    summary:
      "Romail uses Roder for optional AI features. Set up a provider in Roder, then choose a model in Romail’s Assistant settings.",
    image: model,
    alt: "Model picker in Assistant settings with available models grouped by provider.",
    heading: "Connect Roder and pick a model",
    steps: [
      "Review what your provider can process before enabling AI. Mail content used by the assistant can leave your Mac.",
      "Install Roder separately and sign in to your chosen provider. Open Romail and press ⌘J to check the connection.",
      "Press Command–comma and open Assistant → Model. Search by provider or model name, use the arrow keys to highlight a match and press Return.",
    ],
    question: "Why can’t Romail find Roder?",
    answer:
      "Romail looks in ~/.local/bin/roder and then on your PATH. If you installed it elsewhere, set ROMAIL_RODER_PATH to the full path of the executable before launching Romail.",
    related: "canvas",
  },
  {
    slug: "canvas",
    group: "Optional AI",
    title: "Read your daily Canvas briefing",
    summary:
      "Press G then B to open Canvas. With Roder connected, Canvas summarises new mail and highlights conversations that need a reply.",
    image: canvas,
    alt: "A daily Canvas briefing with conversation cards and follow-up tasks.",
    heading: "Review the day’s mail",
    steps: [
      "Set up Roder and choose a briefing time in Settings → Assistant. The default is 07:30.",
      "Open Canvas from the sidebar. Choose Open on a conversation to read the original thread before replying.",
      "Choose Refresh to rewrite today’s briefing. Use the [ and ] keys to move between days.",
      "Try asking “Which messages need a reply from me today?” in Ask Canvas. Check Actions taken for changes and undo options.",
    ],
    question: "What can Canvas do without asking?",
    answer:
      "Canvas can share mail with your model provider, move messages to Trash, change labels, create drafts and run shell commands without approval prompts. Its mail tools can’t send messages or permanently delete mail. Only some actions can be undone.",
    related: "assistant",
  },
];

export type Guide = (typeof guides)[number];
export const library = [
  {
    group: "Getting started",
    title: "Connect Gmail to Romail",
    summary:
      "Install the Mac app, create a Google app password and troubleshoot sign-in.",
    image: setup,
    path: "gmail-setup/",
  },
  ...guides.map((guide) => ({ ...guide, path: "docs/" + guide.slug + "/" })),
];
export const groups = [...new Set(library.map((item) => item.group))];
