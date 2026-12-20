import reply from "../../docs/screenshots/reply.png";
import reading from "../../docs/screenshots/reader-newsletter.png";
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
    blurb:
      "Add a second inbox, switch accounts and choose how much mail to keep offline.",
    reference: {
      title: "Move between inboxes",
      rows: [
        ["⌘0", "Show mail from all connected accounts."],
        ["⌘1 … ⌘9", "Focus on one account by its position in the sidebar."],
        ["G then I", "Go to the inbox for your current selection."],
      ],
    },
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
      "In the sidebar, select All accounts. Press ⌘2 to check the second account on its own.",
    ],
    question: "How much mail is available offline?",
    answer:
      "Check Mail on this Mac for each account. Romail downloads the past year by default. Choose a longer range while online if you’ll need older messages on a flight.",
    related: "search",
  },
  {
    slug: "search",
    blurb: "Find a file by sender, narrow a search and look up older mail.",
    reference: {
      title: "Searches to try",
      rows: [
        ["has:attachment is:unread", "Unread messages with a file attached."],
        ["subject:receipt", "Messages with “receipt” in the subject."],
        [
          "from:sam has:attachment",
          "Files from a sender matching “sam”. Replace sam with an address.",
        ],
        [
          '"project plan" -draft',
          "The exact phrase “project plan” without the word “draft”.",
        ],
      ],
    },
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
    question: "Why can’t I find an older message?",
    answer:
      "Start with ⌘0 and try just the sender’s address. If you’re offline, only downloaded messages appear. Reconnect to search Gmail, or increase Mail on this Mac in Settings → Accounts before you travel.",
    related: "select",
  },
  {
    slug: "shortcuts",
    blurb: "Learn the default keys, change a binding or fix a conflict.",
    reference: {
      title: "A first pass through your inbox",
      rows: [
        ["J / K", "Move to the next or previous conversation."],
        ["Return / U", "Open a conversation or return to the list."],
        ["E / S", "Archive a conversation or give it a star."],
        ["Shift–U", "Mark the current thread unread."],
        ["⌘K", "Find an action by name and run it."],
      ],
    },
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
    blurb:
      "Select a batch of messages and label, move or archive them together.",
    reference: {
      title: "Which action should I use?",
      rows: [
        ["L", "Apply a label and keep the conversations where they are."],
        ["V", "Move the selection to another label."],
        [
          "E",
          "Remove conversations from the inbox. They’re still in All Mail.",
        ],
        ["G then A", "Open All Mail to find archived conversations."],
      ],
    },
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
    blurb:
      "Bring mail back tomorrow, end a snooze early or quiet a noisy thread.",
    reference: {
      title: "Change your mind later",
      rows: [
        ["G then Z", "Open Snoozed to see conversations waiting to return."],
        ["Shift–H", "Bring the selected snoozed thread back now."],
        ["M", "Mute a thread. Press M again on the same thread to unmute it."],
      ],
    },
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
      "Press G then Z to open Snoozed. Select the conversation and press Shift–H if you want it back early.",
    ],
    question: "Why hasn’t a snoozed message returned?",
    answer:
      "Romail keeps the timer on your Mac. If the app was closed at the chosen time, open it again. The conversation returns when Romail runs at or after that time.",
    related: "send-later",
  },
  {
    slug: "notifications",
    blurb: "Set quiet hours, choose VIPs and check missing alerts.",
    reference: {
      title: "Fine-tune new mail alerts",
      rows: [
        ["Accounts", "Choose which inboxes should interrupt you."],
        ["Labels", "Set a rule for mail under a particular label."],
        [
          "Quiet hours",
          "Choose the part of the day when alerts should stay quiet.",
        ],
        [
          "Per-sync limit",
          "Limit how many notifications arrive together when mail catches up.",
        ],
      ],
    },
    group: "Managing your inbox",
    title: "Manage notifications and VIPs",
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
    blurb:
      "Paste an email verification code or recover the last one you copied.",
    reference: {
      title: "Where the code appears",
      rows: [
        [
          "Clipboard",
          "Paste with ⌘V. If you copied something else, use ⌘⇧V in Romail first.",
        ],
        [
          "Screen",
          "Look near the notch or at the top of the display on Macs without a notch.",
        ],
        ["Notification", "The code is hidden in the notification by default."],
      ],
    },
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
      "If you copied something else, switch back to Romail and press Command–Shift–V. Switch back to the sign-in field and paste again.",
    ],
    question: "Why did the code disappear?",
    answer:
      "Romail clears the clipboard after a short time if it still contains the code. Copying it again won’t extend its lifetime. Request a fresh code if the service says it has expired.",
    related: "notifications",
  },
  {
    slug: "reading",
    blurb: "Switch reading layouts or block remote images in newsletters.",
    reference: {
      title: "Choose a reading view",
      rows: [
        [
          "Designed",
          "Keep the layout, colours and formatting supplied by the sender.",
        ],
        ["Readable", "Read styled text without fetching external content."],
        [
          "Remote images",
          "When enabled in Designed view, loading an image can tell the sender when you opened the message.",
        ],
      ],
    },
    group: "Reading and writing",
    title: "Read mail without remote images",
    summary:
      "Choose Readable in the message toolbar for a text view that never loads remote content. To keep the original layout, you can block remote images separately.",
    image: reading,
    alt: "A newsletter open in Romail’s message reader with the layout controls above the message.",
    heading: "Block remote images by default",
    steps: [
      "Press Command–comma and choose Reading.",
      "Leave Show emails as designed (full HTML) on to keep the sender’s layout. Turn off Load remote images.",
      "Open a newsletter. Images embedded in the message can still appear. To switch to styled text, choose Readable in the toolbar.",
    ],
    question: "Why does a newsletter look different in Readable?",
    answer:
      "Readable removes the sender’s layout and lists embedded images as attachments. Choose Designed to restore the layout. Your remote image setting still applies.",
    related: "notifications",
  },
  {
    slug: "reply",
    blurb: "Reply inline, include everyone or pick up an unfinished message.",
    reference: {
      title: "Writing shortcuts",
      rows: [
        ["C", "Start a fresh email."],
        ["R / A", "Reply to the sender or reply to everyone."],
        ["Shift–R", "Write beneath the open conversation."],
        ["F", "Forward the message to someone new."],
        ["⌘⇧A", "Attach a file in the composer."],
        ["⌘⇧C", "Show Cc and Bcc fields in the composer."],
        ["G then D", "Open Drafts."],
      ],
    },
    group: "Reading and writing",
    title: "Reply, forward or start a draft",
    summary:
      "Press R to reply to the sender or Shift–R to write directly beneath the conversation. Use A for Reply All when everyone needs the answer.",
    image: reply,
    alt: "A reply being written beneath the original conversation in Romail.",
    heading: "Reply without losing your place",
    steps: [
      "Open the conversation with Return. Press Shift–R to start an inline reply so you can refer to the message above.",
      "Check the recipients. If the reply should include everyone, use Reply All from the conversation instead.",
      "Write your reply. Press ⌘Return to send now, or ⌘⇧Return to pick a time for later.",
    ],
    question: "Can I undo a send?",
    answer:
      "Press Z while the undo option is still available. Once that window closes, Romail can’t recall a delivered message. To find an unfinished message, press G then D to open Drafts.",
    related: "send-later",
  },
  {
    slug: "send-later",
    blurb: "Choose a delivery time, edit a scheduled message or cancel it.",
    reference: {
      title: "What happens at delivery time?",
      rows: [
        [
          "Mac awake and online",
          "Romail sends the message when it’s due. Check Sent to confirm.",
        ],
        [
          "App closed or Mac asleep",
          "Delivery waits until Romail is running again. Keep your Mac awake for a time-sensitive send.",
        ],
        [
          "Message open for editing",
          "Delivery stays paused. Closing the editor restores the scheduled time unless you cancel it.",
        ],
      ],
    },
    group: "Reading and writing",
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
    blurb:
      "Check delivery, correct an address and retry without sending twice.",
    reference: {
      title: "Where to look for a message",
      rows: [
        ["Drafts", "An unfinished message you haven’t sent yet."],
        ["Scheduled", "Mail waiting for its chosen delivery time."],
        [
          "Outbox",
          "An outgoing message still waiting to send or needing attention.",
        ],
        [
          "Sent",
          "Check here before retrying a message with uncertain delivery.",
        ],
      ],
    },
    group: "Reading and writing",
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
    blurb: "Connect Roder, sign in to a provider and choose a model.",
    reference: {
      title: "Check your setup",
      rows: [
        [
          "⌘J",
          "Open the assistant panel. If Roder is missing, start with the installation check below.",
        ],
        [
          "Settings → Assistant",
          "Review your model and provider before sharing mail.",
        ],
        [
          "G then B",
          "Open Canvas for a daily briefing. Review Canvas permissions before you use it.",
        ],
      ],
    },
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
    blurb: "Review a briefing, ask about today’s mail and inspect changes.",
    reference: {
      title: "Navigate a briefing",
      rows: [
        ["[ / ]", "Move to the previous or next day."],
        ["I", "Ask a question on the current page."],
        ["Refresh", "Rewrite today’s briefing using the latest mail."],
        [
          "Actions taken",
          "Review changes. Select an entry and press Z when undo is available.",
        ],
      ],
    },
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
    blurb: "Install Romail, create an app password and check your first sync.",
    summary:
      "Install the Mac app, create a Google app password and troubleshoot sign-in.",
    image: setup,
    path: "gmail-setup/",
  },
  ...guides.map((guide) => ({ ...guide, path: "docs/" + guide.slug + "/" })),
];
export const groups = [...new Set(library.map((item) => item.group))];
