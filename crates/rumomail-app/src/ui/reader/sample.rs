//! A body that exercises every block and span style the reader can draw.
//!
//! The demo provider's mail is plain text, so its bodies never contain
//! headings, ordered lists, code or emphasis. Tests use this body to cover
//! them, and a `--features screenshot` build shows it in place of the newest
//! message of the open thread when `RUMOMAIL_READER_SAMPLE` is set, so the
//! rich rendering can be looked at.

use rumomail_core::{BodyBlock, RenderedBody, TextSpan};

fn plain(text: &str) -> TextSpan {
    TextSpan::plain(text)
}

fn styled(text: &str, edit: impl FnOnce(&mut TextSpan)) -> TextSpan {
    let mut span = TextSpan::plain(text);
    edit(&mut span);
    span
}

fn link(text: &str, url: &str) -> TextSpan {
    styled(text, |span| span.link = Some(url.to_owned()))
}

pub fn rich_body() -> RenderedBody {
    RenderedBody {
        blocks: vec![
            BodyBlock::Heading {
                level: 1,
                spans: vec![plain("Launch checklist")],
            },
            BodyBlock::Paragraph {
                spans: vec![
                    plain("Hi all, here is where we stand. The "),
                    styled("release candidate", |s| s.bold = true),
                    plain(" is "),
                    styled("almost", |s| s.italic = true),
                    plain(" ready; the "),
                    styled("old plan", |s| s.strikethrough = true),
                    plain(" is gone and the "),
                    styled("new date", |s| s.underline = true),
                    plain(" is Thursday. Details are in "),
                    link("the rollout doc", "https://docs.example.com/rollout"),
                    plain("."),
                ],
            },
            BodyBlock::Heading {
                level: 2,
                spans: vec![plain("Before we ship")],
            },
            BodyBlock::ListItem {
                depth: 1,
                ordinal: Some(1),
                spans: vec![
                    plain("Run "),
                    styled("cargo test --workspace", |s| s.code = true),
                    plain(" on the release branch"),
                ],
            },
            BodyBlock::ListItem {
                depth: 1,
                ordinal: Some(2),
                spans: vec![plain("Tag the build and write the notes")],
            },
            BodyBlock::ListItem {
                depth: 2,
                ordinal: None,
                spans: vec![plain("mention the migration")],
            },
            BodyBlock::ListItem {
                depth: 2,
                ordinal: None,
                spans: vec![
                    plain("link the dashboard: "),
                    link("status.example.com", "https://status.example.com/rumomail"),
                ],
            },
            BodyBlock::Heading {
                level: 3,
                spans: vec![plain("Config")],
            },
            BodyBlock::Preformatted {
                text: "[release]\nchannel = \"stable\"\nrollout = 0.25".to_owned(),
            },
            BodyBlock::Paragraph {
                spans: vec![
                    plain("One odd thing: this link says "),
                    link(
                        "accounts.example.com",
                        "https://login.example-accounts.test/reset",
                    ),
                    plain(" but goes elsewhere; hover it."),
                ],
            },
            BodyBlock::ImagePlaceholder {
                alt: "rollout chart".to_owned(),
            },
            BodyBlock::Rule,
            BodyBlock::Paragraph {
                spans: vec![plain("On Tue, 3 Mar 2026 at 09:14, Jonas Weber wrote:")],
            },
            BodyBlock::Quote {
                depth: 1,
                spans: vec![plain("Are we still on for Thursday?")],
            },
            BodyBlock::Quote {
                depth: 2,
                spans: vec![plain("The candidate build is up.")],
            },
        ],
        blocked_remote_images: 3,
    }
}

/// The display form of the message in the `.eml` file at `path`, as the
/// reader renders it (screenshots of corpus mail with `--features
/// screenshot`). A file that cannot be read shows why.
pub fn eml_body(path: &str, options: &rumomail_core::RenderOptions) -> RenderedBody {
    let parsed = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|raw| rumomail_gmail::mime::parse_rfc822(&raw).map_err(|e| e.to_string()));
    match parsed {
        Ok(parsed) => rumomail_gmail::mime::render_body_with(&parsed.body, options),
        Err(error) => RenderedBody {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![plain(&format!("Could not read {path}: {error}"))],
            }],
            blocked_remote_images: 0,
        },
    }
}

/// The body of the `.eml` at `path` as stored (its HTML part shown as
/// designed in screenshots of corpus mail).
pub fn eml_message_body(path: &str) -> Option<rumomail_core::MessageBody> {
    let raw = std::fs::read(path).ok()?;
    Some(rumomail_gmail::mime::parse_rfc822(&raw).ok()?.body)
}

/// (R7) The `cid:` parts of the `.eml` at `path` that `body` shows, with
/// their bytes, so a screenshot of corpus mail draws its inline images the
/// way the reader does for downloaded ones.
pub fn eml_inline_requests(
    path: &str,
    account: rumomail_core::AccountId,
    message: &rumomail_core::MessageId,
    body: &super::body::PreparedBody,
) -> Vec<super::inline_images::InlineRequest> {
    let Ok(parsed) = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|raw| rumomail_gmail::mime::parse_rfc822(&raw).map_err(|e| e.to_string()))
    else {
        return Vec::new();
    };
    let attachments: Vec<rumomail_core::Attachment> =
        parsed.attachments.iter().map(|a| a.meta.clone()).collect();
    let mut requests = super::inline_images::requests_for(account, message, &attachments, body);
    for request in &mut requests {
        request.bytes = parsed
            .attachments
            .iter()
            .find(|a| a.meta.part_id == request.part_id)
            .map(|a| a.data.clone().into());
    }
    requests
}
