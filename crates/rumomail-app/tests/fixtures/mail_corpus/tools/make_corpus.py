#!/usr/bin/env python3
"""Generate the reader-audit mail corpus (fictional senders, no personal data).

Usage: python3 -I make_corpus.py <out_dir>
"""
import sys, os, base64
from email.message import EmailMessage
from email.mime.multipart import MIMEMultipart
from email.mime.text import MIMEText
from email.mime.base import MIMEBase
from email.mime.image import MIMEImage
from email.mime.message import MIMEMessage
from email import policy, encoders
from email.utils import formatdate, formataddr
from email.header import Header

OUT = sys.argv[1]
ME = "Alex Morgan <alex.morgan@example.com>"
DATE = "Thu, 17 Dec 2026 09:14:00 +0000"

# Small, valid PNGs for inline images and attachments (tools/pngs.py).
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pngs  # noqa: E402
PNG = pngs.screenshot()
INLINE_PNGS = {
    "chart-latency@northwind.example": pngs.latency_chart(),
    "chart-accounts@northwind.example": pngs.accounts_chart(),
    "sig-logo@northwind.example": pngs.logo(),
}


def enc(v):
    try:
        v.encode("ascii"); return v
    except UnicodeEncodeError:
        if "<" in v and v.rstrip().endswith(">"):
            name, addr = v.rsplit("<", 1)
            return formataddr((name.strip(), addr[:-1].strip()), charset="utf-8")
        return Header(v, "utf-8").encode()


def hdr(msg, frm, subject, to=ME, date=DATE, extra=None):
    msg["From"] = enc(frm)
    msg["To"] = to
    msg["Subject"] = enc(subject)
    msg["Date"] = date
    msg["Message-ID"] = "<%s@corpus.example>" % abs(hash(subject))
    msg["MIME-Version"] = "1.0"
    for k, v in (extra or {}).items():
        msg[k] = v
    return msg


def alt(plain, html, charset="utf-8"):
    m = MIMEMultipart("alternative")
    m.attach(MIMEText(plain, "plain", charset))
    m.attach(MIMEText(html, "html", charset))
    return m


def write(name, msg):
    data = msg.as_bytes(policy=policy.SMTP)
    with open(os.path.join(OUT, name), "wb") as f:
        f.write(data)


# ---------------------------------------------------------------------------
# 01 Substack-like newsletter
# ---------------------------------------------------------------------------
LONG_POST = "https://paperline.letters.example/p/the-quiet-economics-of-small-software?utm_source=post-email-title&publication_id=1184922&post_id=153829441&utm_campaign=email-post-title&isFreemail=true&r=2k9x1&triedRedirect=true&utm_medium=email"
plain01 = f"""View this post on the web at {LONG_POST}

The quiet economics of small software
Why the best tools are built by two people and a cat

[https://substackcdn.example/image/fetch/w_1456,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fsubstack-post-media.s3.amazonaws.com%2Fpublic%2Fimages%2Fa1b2c3d4-hero.png]

Hi friends,

Last month I spent a lot of time talking to people who build software alone or in very small teams. A pattern emerged that I want to write down before it fades: the economics of small software are not the economics of startups with fewer people. They are a different animal altogether.

Here is what I heard, over and over:

* Support is the product. Every reply is a chance to learn.
* Pricing is a conversation, not a spreadsheet.
* The roadmap is whatever the most articulate customer asked for last.

1. Keep the surface small.
2. Charge from day one.
3. Write everything down.

> "We never had a growth team. We had a changelog and a mailing list."
> -- a founder who asked not to be named

If you only read one thing this week, make it this essay by Maya Okafor ( https://okafor.blog.example/2026/12/on-staying-small?ref=paperline ).

Thanks for reading Paperline! Subscribe for free to receive new posts and support my work.

Like ( https://paperline.letters.example/action/disable_email?token=eyJ1c2VyX2lkIjoyNzk0MTEsInBvc3RfaWQiOjE1MzgyOTQ0MSwiaWF0IjoxNzY2MDAwMDAwLCJleHAiOjE3Njg1OTIwMDAsImlzcyI6InB1Yi0xMTg0OTIyIiwic3ViIjoicG9zdC1yZWFjdGlvbiJ9.Zm9vYmFyYmF6cXV4&redirect=%2Fp%2Fthe-quiet-economics-of-small-software%3Faction%3Dlike )
Comment ( https://paperline.letters.example/p/the-quiet-economics-of-small-software/comments?utm_source=substack&utm_medium=email&action=post-comment )
Restack ( https://open.substack.example/pub/paperline/p/the-quiet-economics-of-small-software?utm_source=substack&utm_medium=email&utm_content=share&action=restack-comment )

© 2026 Paperline
548 Market Street PMB 72296, San Francisco, CA 94104
Unsubscribe ( https://paperline.letters.example/action/disable_email?token=eyJ1c2VyX2lkIjoyNzk0MTEsInBvc3RfaWQiOjE1MzgyOTQ0MSwiaWF0IjoxNzY2MDAwMDAwfQ.YmF6 )

Get the app ( https://substack.example/app/app-store-redirect?utm_campaign=app-marketing&utm_content=web-footer-button ) Start writing ( https://substack.example/signup?utm_source=substack&utm_medium=web&utm_content=footer )
"""
html01 = f"""<!DOCTYPE html><html><head><meta charset="utf-8"><style>
.post-title{{font-size:32px;font-weight:700}} @media (max-width:600px){{.c{{width:100%!important}}}}
</style></head><body style="margin:0;padding:0;background:#ffffff">
<div style="display:none;font-size:1px;color:#ffffff;line-height:1px;max-height:0px;max-width:0px;opacity:0;overflow:hidden">Why the best tools are built by two people and a cat&#8199;&#65279;&#847; &#8199;&#65279;&#847; &#8199;&#65279;&#847; &#8199;&#65279;&#847; </div>
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0"><tr><td align="center">
<table role="presentation" class="c" width="550" cellpadding="0" cellspacing="0" border="0">
<tr><td style="padding:12px 0;text-align:right"><a href="{LONG_POST}" style="color:#777;font-size:12px">View in browser</a></td></tr>
<tr><td align="center"><a href="https://paperline.letters.example/"><img src="https://substackcdn.example/image/fetch/w_96/paperline-logo.png" width="48" height="48" alt="Paperline"></a></td></tr>
<tr><td align="center" style="padding:8px 0"><span style="font-family:Georgia,serif;font-size:14px;color:#777">Paperline</span></td></tr>
<tr><td>
<h1 class="post-title" style="font-size:32px;line-height:38px;font-family:Georgia,serif;margin:16px 0 4px"><a href="{LONG_POST}" style="color:#111;text-decoration:none">The quiet economics of small software</a></h1>
<h3 style="font-weight:400;color:#777;margin:0 0 12px">Why the best tools are built by two people and a cat</h3>
<table role="presentation" cellpadding="0" cellspacing="0"><tr>
<td><img src="https://substackcdn.example/image/fetch/w_64/author.png" width="32" height="32" alt="" style="border-radius:16px"></td>
<td style="padding-left:8px;font-size:13px;color:#777"><a href="https://substack.example/@jordanlee" style="color:#777">Jordan Lee</a><br>Dec 17</td></tr></table>
<table role="presentation" width="100%" style="margin:12px 0"><tr>
<td align="center" style="border:1px solid #ddd;border-radius:20px;padding:6px 14px"><a href="https://paperline.letters.example/action/like" style="color:#333;text-decoration:none"><img src="https://substackcdn.example/icon/heart.png" width="18" height="18" alt="">&nbsp;<span>12</span></a></td>
<td align="center" style="border:1px solid #ddd;border-radius:20px;padding:6px 14px"><a href="https://paperline.letters.example/p/x/comments" style="color:#333;text-decoration:none"><img src="https://substackcdn.example/icon/comment.png" width="18" height="18" alt="">&nbsp;<span>3</span></a></td>
<td align="center" style="border:1px solid #ddd;border-radius:20px;padding:6px 14px"><a href="https://open.substack.example/restack" style="color:#333;text-decoration:none"><img src="https://substackcdn.example/icon/restack.png" width="18" height="18" alt="">&nbsp;<span>Restack</span></a></td>
<td align="right"><a href="https://substack.example/app" style="background:#ff6719;color:#fff;border-radius:4px;padding:8px 14px;text-decoration:none;font-weight:600">READ IN APP</a></td>
</tr></table>
<div class="captioned-image-container"><figure><a href="https://substackcdn.example/image/fetch/w_1456/hero.png"><img src="https://substackcdn.example/image/fetch/w_1100/hero.png" width="550" height="309" alt="A small workshop with a single desk and a cat asleep on a keyboard"></a><figcaption style="font-size:13px;color:#777;text-align:center">Photo: the author's workshop, 2026.</figcaption></figure></div>
<p>Hi friends,</p>
<p>Last month I spent a lot of time talking to people who build software alone or in very small teams. A pattern emerged that I want to write down before it fades: the economics of small software are <em>not</em> the economics of startups with fewer people. They are a different animal altogether.</p>
<p>Here is what I heard, over and over:</p>
<ul><li><p><strong>Support is the product.</strong> Every reply is a chance to learn.</p></li><li><p><strong>Pricing is a conversation,</strong> not a spreadsheet.</p><p>(One founder raised prices four times in a year and lost two customers.)</p></li><li><p>The roadmap is whatever the most articulate customer asked for last.</p></li></ul>
<ol><li><p>Keep the surface small.</p></li><li><p>Charge from day one.</p></li><li><p>Write everything down.</p></li></ol>
<blockquote><p>We never had a growth team. We had a changelog and a mailing list.</p><p>Every Friday we wrote down what shipped, what broke, and what we learned.</p><p>That list is now four hundred issues long, and it is the best thing we own.</p></blockquote>
<p>If you only read one thing this week, make it <a href="https://okafor.blog.example/2026/12/on-staying-small?ref=paperline">this essay by Maya Okafor</a>.</p>
<div class="subscription-widget-wrap"><div class="subscription-widget"><p class="cta-caption" style="text-align:center">Thanks for reading Paperline! Subscribe for free to receive new posts and support my work.</p><table role="presentation" align="center"><tr><td style="background:#ff6719;border-radius:4px"><a href="https://paperline.letters.example/subscribe?utm_source=email&utm_campaign=email-subscribe" style="display:inline-block;padding:12px 24px;color:#ffffff;font-weight:600;text-decoration:none">Subscribe</a></td></tr></table></div></div>
<h2 style="font-size:22px">Links I liked</h2>
<p><span style="font-weight:700">Tools.</span> A <a href="https://tools.example/sqlite-everywhere">small database that went everywhere</a>.<br><span style="font-weight:700">Reading.</span> <a href="https://books.example/the-goal">The Goal</a>, again.</p>
<p>See you next week,<br>Jordan</p>
<hr style="border:none;border-top:1px solid #eee">
<table role="presentation" width="100%"><tr><td align="center" style="font-size:12px;color:#999;line-height:18px">
<a href="https://paperline.letters.example/action/like" style="color:#999">Like</a> &middot; <a href="https://paperline.letters.example/p/x/comments" style="color:#999">Comment</a> &middot; <a href="https://open.substack.example/restack" style="color:#999">Restack</a><br><br>
&copy; 2026 Paperline<br>548 Market Street PMB 72296, San Francisco, CA 94104<br>
<a href="https://paperline.letters.example/action/disable_email?token=eyJ1c2VyX2lkIjoyNzk0MTF9.YmF6" style="color:#999">Unsubscribe</a><br><br>
<a href="https://substack.example/app/app-store-redirect"><img src="https://substackcdn.example/img/app-store-badge.png" alt="Download on the App Store" width="120" height="40"></a> <a href="https://substack.example/signup"><img src="https://substackcdn.example/img/publish.png" alt="Start writing" width="120" height="40"></a>
</td></tr></table>
</td></tr></table></td></tr></table>
<img src="https://eotrx.substackcdn.example/open?token=abc" width="1" height="1" alt="" style="display:block">
</body></html>"""
m = alt(plain01, html01)
hdr(m, "Jordan Lee from Paperline <paperline@letters.example>", "The quiet economics of small software",
    extra={"List-Unsubscribe": "<https://paperline.letters.example/action/disable_email?token=x>",
           "List-Unsubscribe-Post": "List-Unsubscribe=One-Click"})
write("01-newsletter-substack.eml", m)

# ---------------------------------------------------------------------------
# 02 Receipt / invoice
# ---------------------------------------------------------------------------
plain02 = """Receipt from Northwind Cloud #2231-8871

Amount paid        $142.18
Date paid          Dec 17, 2026
Payment method     VISA - 4242

SUMMARY
----------------------------------------------------------------------
Team plan (5 seats) x 1                                        $120.00
  Dec 17, 2026 - Jan 17, 2027
Extra storage 200 GB x 2                                        $10.00
----------------------------------------------------------------------
Subtotal                                                       $130.00
Tax (9.375%)                                                    $12.18
----------------------------------------------------------------------
Amount paid                                                    $142.18

Download invoice: https://pay.northwind.example/receipts/acct_1Mx2/inv_9QaZ/pdf?s=em
Download receipt: https://pay.northwind.example/receipts/acct_1Mx2/rcpt_7HbT/pdf?s=em

If you have any questions, contact us at billing@northwind.example or call +1 415-555-0142.

Northwind Cloud, Inc. 1 Harbor Way, Oakland, CA 94607
"""
html02 = """<html><body style="background:#f6f9fc;margin:0">
<table width="100%" bgcolor="#f6f9fc"><tr><td align="center">
<table width="600" bgcolor="#ffffff" style="border-radius:8px" cellpadding="0" cellspacing="0">
<tr><td style="padding:32px 48px"><img src="https://cdn.northwind.example/email/logo@2x.png" alt="Northwind Cloud" width="120" height="28"></td></tr>
<tr><td style="padding:0 48px"><span style="font-size:24px;line-height:32px;color:#32325d">Receipt from Northwind Cloud</span><br><span style="font-size:15px;color:#8898aa">Receipt #2231-8871</span></td></tr>
<tr><td style="padding:24px 48px"><table width="100%"><tr>
<td><span style="font-size:11px;text-transform:uppercase;color:#8898aa;font-weight:bold">Amount paid</span><br><span style="font-size:15px;color:#525f7f">$142.18</span></td>
<td><span style="font-size:11px;text-transform:uppercase;color:#8898aa;font-weight:bold">Date paid</span><br><span style="font-size:15px;color:#525f7f">Dec 17, 2026</span></td>
<td><span style="font-size:11px;text-transform:uppercase;color:#8898aa;font-weight:bold">Payment method</span><br><img src="https://cdn.northwind.example/email/visa.png" alt="Visa" width="16" height="11"> <span style="font-size:15px;color:#525f7f">- 4242</span></td>
</tr></table></td></tr>
<tr><td style="padding:0 48px"><span style="font-size:11px;text-transform:uppercase;color:#8898aa;font-weight:bold">Summary</span></td></tr>
<tr><td style="padding:8px 48px"><table width="100%" bgcolor="#f6f9fc" style="border-radius:4px" cellpadding="8">
<tr><td style="color:#525f7f">Team plan (5 seats) &times; 1<br><span style="color:#8898aa;font-size:12px">Dec 17, 2026 &ndash; Jan 17, 2027</span></td><td align="right" style="color:#525f7f">$120.00</td></tr>
<tr><td style="color:#525f7f">Extra storage 200 GB &times; 2</td><td align="right" style="color:#525f7f">$10.00</td></tr>
<tr><td colspan="2"><hr style="border:0;border-top:1px solid #e6ebf1"></td></tr>
<tr><td style="color:#525f7f">Subtotal</td><td align="right">$130.00</td></tr>
<tr><td style="color:#525f7f">Tax (9.375%)</td><td align="right">$12.18</td></tr>
<tr><td style="color:#525f7f"><strong>Amount paid</strong></td><td align="right"><strong>$142.18</strong></td></tr>
</table></td></tr>
<tr><td style="padding:24px 48px" align="center"><table><tr>
<td style="background:#635bff;border-radius:4px;padding:10px 18px"><a href="https://pay.northwind.example/receipts/acct_1Mx2/inv_9QaZ/pdf?s=em" style="color:#fff;text-decoration:none;font-weight:600">Download invoice</a></td>
<td width="12"></td>
<td style="border:1px solid #635bff;border-radius:4px;padding:10px 18px"><a href="https://pay.northwind.example/receipts/acct_1Mx2/rcpt_7HbT/pdf?s=em" style="color:#635bff;text-decoration:none;font-weight:600">Download receipt</a></td>
</tr></table></td></tr>
<tr><td style="padding:0 48px 32px;color:#8898aa;font-size:13px">If you have any questions, contact us at <a href="mailto:billing@northwind.example">billing@northwind.example</a> or call <a href="tel:+14155550142">+1 415-555-0142</a>.</td></tr>
</table>
<p style="color:#8898aa;font-size:12px">Northwind Cloud, Inc. 1 Harbor Way, Oakland, CA 94607</p>
</td></tr></table></body></html>"""
m = alt(plain02, html02)
hdr(m, "Northwind Cloud <receipts+acct_1Mx2@northwind.example>", "Your receipt from Northwind Cloud #2231-8871")
write("02-receipt-alternative.eml", m)
# the same receipt, HTML only (many senders send only HTML)
m = MIMEText(html02, "html", "utf-8")
hdr(m, "Northwind Cloud <receipts+acct_1Mx2@northwind.example>", "Your receipt from Northwind Cloud #2231-8871 (HTML only)")
write("02b-receipt-html-only.eml", m)

# ---------------------------------------------------------------------------
# 03 GitHub PR notification
# ---------------------------------------------------------------------------
plain03 = """@mayaokafor requested your review on this pull request.

Sync: stop polling IMAP IDLE every 100 ms; wake on the socket instead.
This replaces the LineIo tick with a blocking read and a shutdown pipe, so
an idle account costs nothing.

Fixes #812.

You can view, comment on, or merge this pull request online at:

  https://github.com/northwind-oss/mailroom/pull/846

Commit Summary

  * 3f1c2ab idle: block on the socket instead of polling
  * 9d0e771 idle: add a shutdown pipe so stop() is immediate
  * c41aa02 tests: idle costs no wake-ups

File Changes

(4 files https://github.com/northwind-oss/mailroom/pull/846/files)

  * M crates/mailroom-imap/src/idle.rs (88)
  * M crates/mailroom-imap/src/lineio.rs (41)
  * A crates/mailroom-imap/tests/idle_wakeups.rs (64)
  * M CHANGELOG.md (2)

Patch Links:

  * https://github.com/northwind-oss/mailroom/pull/846.patch
  * https://github.com/northwind-oss/mailroom/pull/846.diff

--
Reply to this email directly, view it on GitHub:
https://github.com/northwind-oss/mailroom/pull/846
You are receiving this because your review was requested.

Message ID: <northwind-oss/mailroom/pull/846@github.com>
"""
html03 = """<p></p>
<p><a class="user-mention notranslate" href="https://github.com/mayaokafor">@mayaokafor</a> requested your review on this pull request.</p>
<p dir="auto">Sync: stop polling IMAP IDLE every 100&nbsp;ms; wake on the socket instead.<br>
This replaces the <code class="notranslate">LineIo</code> tick with a blocking read and a shutdown pipe, so an idle account costs nothing.</p>
<p dir="auto">Fixes <a class="issue-link js-issue-link" href="https://github.com/northwind-oss/mailroom/issues/812">#812</a>.</p>
<hr>
<h4>You can view, comment on, or merge this pull request online at:</h4>
<p>&nbsp;&nbsp;<a href="https://github.com/northwind-oss/mailroom/pull/846">https://github.com/northwind-oss/mailroom/pull/846</a></p>
<h4>Commit Summary</h4>
<ul>
  <li><a href="https://github.com/northwind-oss/mailroom/pull/846/commits/3f1c2ab">3f1c2ab</a> idle: block on the socket instead of polling</li>
  <li><a href="https://github.com/northwind-oss/mailroom/pull/846/commits/9d0e771">9d0e771</a> idle: add a shutdown pipe so stop() is immediate</li>
  <li><a href="https://github.com/northwind-oss/mailroom/pull/846/commits/c41aa02">c41aa02</a> tests: idle costs no wake-ups</li>
</ul>
<h4 style="display: inline-block">File Changes </h4> <p style="display: inline">(<a href="https://github.com/northwind-oss/mailroom/pull/846/files">4&nbsp;files</a>)</p>
<ul>
  <li><strong>M</strong> <a href="https://github.com/northwind-oss/mailroom/pull/846/files#diff-0">crates/mailroom-imap/src/idle.rs</a> (88)</li>
  <li><strong>M</strong> <a href="https://github.com/northwind-oss/mailroom/pull/846/files#diff-1">crates/mailroom-imap/src/lineio.rs</a> (41)</li>
  <li><strong>A</strong> <a href="https://github.com/northwind-oss/mailroom/pull/846/files#diff-2">crates/mailroom-imap/tests/idle_wakeups.rs</a> (64)</li>
  <li><strong>M</strong> <a href="https://github.com/northwind-oss/mailroom/pull/846/files#diff-3">CHANGELOG.md</a> (2)</li>
</ul>
<h4>Patch Links:</h4>
<ul>
  <li><a href="https://github.com/northwind-oss/mailroom/pull/846.patch">https://github.com/northwind-oss/mailroom/pull/846.patch</a></li>
  <li><a href="https://github.com/northwind-oss/mailroom/pull/846.diff">https://github.com/northwind-oss/mailroom/pull/846.diff</a></li>
</ul>
<p style="font-size:small;-webkit-text-size-adjust:none;color:#666;">&mdash;<br />Reply to this email directly, <a href="https://github.com/northwind-oss/mailroom/pull/846">view it on GitHub</a>, or <a href="https://github.com/notifications/unsubscribe-auth/AAB3XK2LONGTOKENQWERTYUIOPASDFGHJKL">unsubscribe</a>.<br />You are receiving this because your review was requested.<img src="https://github.com/notifications/beacon/AAB3XK2LONGTOKEN.gif" height="1" width="1" alt="" /><span style="color: transparent; font-size: 0; display: none; visibility: hidden; overflow: hidden; opacity: 0; width: 0; height: 0; max-width: 0; max-height: 0; mso-hide: all">Message ID: <span>&lt;northwind-oss/mailroom/pull/846@github.com&gt;</span></span></p>
<script type="application/ld+json">[{"@context":"http://schema.org","@type":"EmailMessage","potentialAction":{"@type":"ViewAction","target":"https://github.com/northwind-oss/mailroom/pull/846","url":"https://github.com/northwind-oss/mailroom/pull/846","name":"View Pull Request"},"description":"View this Pull Request on GitHub"}]</script>"""
m = alt(plain03, html03)
hdr(m, "Maya Okafor <notifications@github.com>", "[northwind-oss/mailroom] Sync: stop polling IMAP IDLE every 100 ms (PR #846)",
    extra={"List-ID": "northwind-oss/mailroom <mailroom.northwind-oss.github.com>",
           "List-Unsubscribe": "<mailto:unsub+AAB3XK2@reply.github.com>, <https://github.com/notifications/unsubscribe/AAB3XK2>"})
write("03-github-pr-review-request.eml", m)

# ---------------------------------------------------------------------------
# 04 CI failure (HTML only, table layout, status icons)
# ---------------------------------------------------------------------------
html04 = """<!DOCTYPE html><html><body style="background:#f6f8fa;margin:0;padding:0">
<table width="100%" cellpadding="0" cellspacing="0"><tr><td align="center" style="padding:24px">
<table width="544" cellpadding="0" cellspacing="0" style="background:#fff;border:1px solid #d0d7de;border-radius:6px">
<tr><td style="padding:16px 24px"><img src="https://github.githubassets.example/images/email/global/octocat-logo.png" width="32" height="32" alt="GitHub"></td></tr>
<tr><td style="padding:0 24px"><h2 style="font-size:20px;font-weight:400;margin:0">[northwind-oss/mailroom] <strong>Run failed</strong>: CI - main (3f1c2ab)</h2></td></tr>
<tr><td style="padding:16px 24px">
<table width="100%" cellpadding="0" cellspacing="0" style="border:1px solid #d0d7de;border-radius:6px">
<tr><td style="padding:8px 16px;background:#f6f8fa;border-bottom:1px solid #d0d7de" colspan="3"><strong>CI</strong> &middot; workflow run <a href="https://github.com/northwind-oss/mailroom/actions/runs/12938471122">#1844</a> &middot; triggered by push to <code>main</code></td></tr>
<tr><td width="24" style="padding:8px 0 8px 16px"><img src="https://github.githubassets.example/images/email/icons/x-circle-fill-red.png" width="16" height="16" alt="failed"></td><td style="padding:8px"><a href="https://github.com/northwind-oss/mailroom/actions/runs/12938471122/job/36088911101">test (macos-14, stable)</a></td><td align="right" style="padding:8px 16px;color:#57606a">Failed in 4 minutes and 12 seconds</td></tr>
<tr><td width="24" style="padding:8px 0 8px 16px"><img src="https://github.githubassets.example/images/email/icons/check-circle-fill-green.png" width="16" height="16" alt="succeeded"></td><td style="padding:8px"><a href="https://github.com/northwind-oss/mailroom/actions/runs/12938471122/job/36088911102">clippy</a></td><td align="right" style="padding:8px 16px;color:#57606a">Succeeded in 1 minute and 3 seconds</td></tr>
<tr><td width="24" style="padding:8px 0 8px 16px"><img src="https://github.githubassets.example/images/email/icons/check-circle-fill-green.png" width="16" height="16" alt="succeeded"></td><td style="padding:8px"><a href="https://github.com/northwind-oss/mailroom/actions/runs/12938471122/job/36088911103">fmt</a></td><td align="right" style="padding:8px 16px;color:#57606a">Succeeded in 12 seconds</td></tr>
<tr><td width="24" style="padding:8px 0 8px 16px"><img src="https://github.githubassets.example/images/email/icons/skip-fill-gray.png" width="16" height="16" alt="skipped"></td><td style="padding:8px"><a href="https://github.com/northwind-oss/mailroom/actions/runs/12938471122/job/36088911104">release</a></td><td align="right" style="padding:8px 16px;color:#57606a">Skipped</td></tr>
</table></td></tr>
<tr><td style="padding:0 24px 8px"><strong>Annotations</strong></td></tr>
<tr><td style="padding:0 24px"><table width="100%" style="border-left:3px solid #cf222e;background:#ffebe9"><tr><td style="padding:8px 12px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px">test (macos-14, stable)<br>thread 'idle_costs_no_wakeups' panicked at crates/mailroom-imap/tests/idle_wakeups.rs:41:5:<br>assertion `left == right` failed<br>&nbsp;&nbsp;left: 37<br>&nbsp;right: 0</td></tr></table></td></tr>
<tr><td style="padding:24px" align="center"><a href="https://github.com/northwind-oss/mailroom/actions/runs/12938471122" style="background:#1f883d;color:#ffffff;border-radius:6px;padding:8px 16px;text-decoration:none;font-weight:600;display:inline-block">View workflow run</a></td></tr>
</table>
<p style="font-size:12px;color:#57606a;padding:16px">You are receiving this email because you are subscribed to GitHub Actions notifications for this repository.<br><a href="https://github.com/settings/notifications" style="color:#0969da">Manage your GitHub Actions notifications</a></p>
<p style="font-size:12px;color:#57606a">GitHub, Inc. &#9679;88 Colin P Kelly Jr Street &#9679;San Francisco, CA 94107</p>
</td></tr></table></body></html>"""
m = MIMEText(html04, "html", "utf-8")
hdr(m, "GitHub <notifications@github.com>", "[northwind-oss/mailroom] Run failed: CI - main (3f1c2ab)")
write("04-ci-run-failed-html.eml", m)

# ---------------------------------------------------------------------------
# 05 Jira notification (HTML only)
# ---------------------------------------------------------------------------
html05 = """<html><body style="font-family:-apple-system,Segoe UI,sans-serif;font-size:14px;color:#172b4d">
<table width="100%" cellpadding="0" cellspacing="0" style="background:#f4f5f7"><tr><td style="padding:16px">
<table width="100%" style="background:#fff;border-radius:3px" cellpadding="0" cellspacing="0">
<tr><td style="padding:12px 16px"><table><tr>
<td><img src="https://avatar-management.example/avatar/5f9e/48" width="32" height="32" alt="Priya Raman" style="border-radius:50%"></td>
<td style="padding-left:8px"><a href="https://northwind.atlassian.example/secure/ViewProfile.jspa?accountId=5f9e" style="color:#0052cc;text-decoration:none">Priya Raman</a> <span style="color:#6b778c">changed 2 fields and commented</span></td></tr></table></td></tr>
<tr><td style="padding:0 16px"><table><tr><td><img src="https://northwind.atlassian.example/images/icons/issuetypes/bug.png" width="16" height="16" alt="Bug"></td>
<td><a href="https://northwind.atlassian.example/browse/MAIL-1287?atlOrigin=eyJpIjoiNWQ4ZGFhZjk1YzdkNDY3Zjk2ZjRlNDQ0MjAzZjI0NGYiLCJwIjoiaiJ9" style="color:#0052cc">MAIL-1287</a></td></tr></table>
<h1 style="font-size:20px;margin:4px 0 12px"><a href="https://northwind.atlassian.example/browse/MAIL-1287" style="color:#172b4d;text-decoration:none">Reader toolbar overflows at ~1000 pt window width</a></h1></td></tr>
<tr><td style="padding:0 16px"><table cellpadding="4" cellspacing="0" style="font-size:14px">
<tr><td style="color:#6b778c;width:120px">Status</td><td><span style="background:#dfe1e6;border-radius:3px;padding:0 4px;font-size:11px;font-weight:bold;text-transform:uppercase">To Do</span> &rarr; <span style="background:#deebff;color:#0747a6;border-radius:3px;padding:0 4px;font-size:11px;font-weight:bold;text-transform:uppercase">In Progress</span></td></tr>
<tr><td style="color:#6b778c">Assignee</td><td><del style="color:#6b778c">Unassigned</del> &rarr; Priya Raman</td></tr>
<tr><td style="color:#6b778c">Priority</td><td><img src="https://northwind.atlassian.example/images/icons/priorities/high.svg" width="16" height="16" alt="High"> High</td></tr>
<tr><td style="color:#6b778c">Sprint</td><td>Mail 2026-51</td></tr>
</table></td></tr>
<tr><td style="padding:12px 16px"><div style="border-left:2px solid #dfe1e6;padding-left:12px">
<p>Repro on a 13" display with the sidebar open:</p>
<ol><li>Open any thread with attachments</li><li>Resize the window to ~1000&nbsp;pt</li><li>The <strong>Snooze</strong> and <strong>More</strong> buttons are clipped</li></ol>
<p>Expected: overflow into the <tt>…</tt> menu. Stack trace from the log:</p>
<div class="code panel" style="border:1px solid #ccc"><div class="codeContent panelContent"><pre class="code-java">WARN reader::toolbar: 3 items do not fit (needed 1084 px, have 962 px)
WARN reader::toolbar: overflow menu not built (no items marked collapsible)</pre></div></div>
<p>cc <a href="https://northwind.atlassian.example/secure/ViewProfile.jspa?accountId=7a1b" class="user-hover">Alex Morgan</a></p>
</div></td></tr>
<tr><td style="padding:8px 16px 16px"><a href="https://northwind.atlassian.example/browse/MAIL-1287#add-comment" style="display:inline-block;border:1px solid #dfe1e6;border-radius:3px;padding:4px 10px;color:#42526e;text-decoration:none">Add comment</a></td></tr>
</table>
<p style="color:#6b778c;font-size:12px">Get Jira notifications on your phone! Download the Jira Cloud app for <a href="https://play.google.example/jira">Android</a> or <a href="https://apps.apple.example/jira">iOS</a>.<br>
<a href="https://northwind.atlassian.example/secure/ViewProfile.jspa#notifications">Manage notifications</a> &bull; <a href="https://northwind.atlassian.example/feedback">Give feedback</a> &bull; <a href="https://www.atlassian.example/legal/privacy-policy">Privacy policy</a></p>
<p style="color:#6b778c;font-size:12px">This message was sent by Atlassian Jira (v1001.0.0-SNAPSHOT#100278-sha1:a3e9cf2)</p>
</td></tr></table></body></html>"""
m = MIMEText(html05, "html", "utf-8")
hdr(m, "Priya Raman (Jira) <jira@northwind.atlassian.example>", "[JIRA] (MAIL-1287) Reader toolbar overflows at ~1000 pt window width")
write("05-jira-update-html.eml", m)

# ---------------------------------------------------------------------------
# 06 Calendar invite
# ---------------------------------------------------------------------------
plain06 = """Design review: reading column
Friday Dec 18, 2026 ⋅ 10:30am – 11:15am (Pacific Time - Los Angeles)

Join with Google Meet
https://meet.google.example/abc-defg-hij

Join by phone
(US) +1 415-555-0177 PIN: 482 913 552#

More phone numbers: https://tel.meet.example/abc-defg-hij?pin=4829135520911&hs=7

Agenda:
- Reading measure (60-80 chars)
- Link presentation
- Tables in receipts

Organizer
Priya Raman
priya@northwind.example

Guests
Priya Raman - organizer
Alex Morgan
Jonas Weber
View all guest info https://calendar.google.example/calendar/event?action=VIEW&eid=NXQ4ZmdmMmJsYTB2cmZ0bmJ0cjZvaGxzaGcgYWxleC5tb3JnYW5AZXhhbXBsZS5jb20&tok=MjQjcHJpeWFAbm9ydGh3aW5kLmV4YW1wbGU&ctz=America%2FLos_Angeles&hl=en&es=0

Reply for alex.morgan@example.com and view more details https://calendar.google.example/calendar/event?action=VIEW&eid=NXQ4ZmdmMmJsYTB2cmZ0bmJ0cjZvaGxzaGc&tok=MjQ&ctz=America%2FLos_Angeles&hl=en&es=0
Your attendance is optional.

~~//~~
Invitation from Google Calendar: https://calendar.google.example/calendar/

You are receiving this email because you are an attendee on the event. To stop receiving future updates for this event, decline this event.

Forwarding this invitation could allow any recipient to send a response to the organizer, be added to the guest list, invite others regardless of their own invitation status, or modify your RSVP. Learn more https://support.google.example/calendar/answer/37135#forwarding
"""
html06 = """<span itemscope itemtype="http://schema.org/InformAction"><span style="display:none" itemprop="about" itemscope itemtype="http://schema.org/Person"><meta itemprop="description" content="Invitation from Priya Raman"/></span></span>
<div style=""><table cellspacing="0" cellpadding="0" style="width:100%;max-width:600px" role="presentation"><tr><td style="padding:24px 24px 0">
<h2 style="font-size:20px;font-weight:400;color:#3c4043;margin:0">Design review: reading column</h2>
<table role="presentation" style="margin-top:16px"><tr><td style="vertical-align:top;padding-right:8px"><img src="https://calendar.google.example/static/calendar_clock.png" width="20" height="20" alt="When"></td><td><span style="color:#3c4043">Friday Dec 18, 2026 &#8901; 10:30am &ndash; 11:15am (Pacific Time - Los Angeles)</span></td></tr></table>
<table role="presentation" style="margin-top:16px"><tr><td style="background:#1a73e8;border-radius:4px"><a href="https://meet.google.example/abc-defg-hij?hs=224" style="color:#fff;padding:10px 24px;display:inline-block;text-decoration:none;font-weight:500">Join with Google Meet</a></td><td style="padding-left:12px"><a href="https://meet.google.example/abc-defg-hij" style="color:#3c4043">meet.google.example/abc-defg-hij</a></td></tr></table>
<p style="color:#3c4043"><strong>Join by phone</strong><br>(US) <a href="tel:+1-415-555-0177;482913552#">+1 415-555-0177</a><br>PIN: 482 913 552#</p>
<p><a href="https://tel.meet.example/abc-defg-hij?pin=4829135520911&amp;hs=7">More phone numbers</a></p>
<div style="color:#3c4043">Agenda:<br><ul><li>Reading measure (60&ndash;80 chars)</li><li>Link presentation</li><li>Tables in receipts</li></ul></div>
<table role="presentation" style="margin-top:16px"><tr><td style="vertical-align:top;width:120px;color:#70757a">Organizer</td><td><span style="color:#3c4043">Priya Raman</span><br><a href="mailto:priya@northwind.example" style="color:#70757a">priya@northwind.example</a></td></tr>
<tr><td style="vertical-align:top;color:#70757a">Guests</td><td><div><span>Priya Raman</span><span style="color:#70757a"> - organizer</span></div><div><span>Alex Morgan</span></div><div><span>Jonas Weber</span></div><a href="https://calendar.google.example/calendar/event?action=VIEW&amp;eid=NXQ4&amp;tok=MjQ" style="color:#1a73e8">View all guest info</a></td></tr></table>
<div style="margin-top:24px;border-top:1px solid #dadce0;padding-top:16px"><span style="color:#3c4043">Reply for <a href="mailto:alex.morgan@example.com" style="color:inherit">alex.morgan@example.com</a></span>
<table role="presentation" style="margin-top:8px"><tr>
<td style="border:1px solid #dadce0;border-radius:16px"><a href="https://calendar.google.example/calendar/event?action=RESPOND&amp;eid=NXQ4&amp;rst=1&amp;tok=MjQ" style="padding:6px 12px;display:inline-block;color:#3c4043;text-decoration:none">Yes</a></td>
<td style="border:1px solid #dadce0;border-radius:16px"><a href="https://calendar.google.example/calendar/event?action=RESPOND&amp;eid=NXQ4&amp;rst=2&amp;tok=MjQ" style="padding:6px 12px;display:inline-block;color:#3c4043;text-decoration:none">No</a></td>
<td style="border:1px solid #dadce0;border-radius:16px"><a href="https://calendar.google.example/calendar/event?action=RESPOND&amp;eid=NXQ4&amp;rst=3&amp;tok=MjQ" style="padding:6px 12px;display:inline-block;color:#3c4043;text-decoration:none">Maybe</a></td>
<td style="border:1px solid #dadce0;border-radius:16px"><a href="https://calendar.google.example/calendar/event?action=VIEW&amp;eid=NXQ4&amp;tok=MjQ" style="padding:6px 12px;display:inline-block;color:#3c4043;text-decoration:none">More options</a></td>
</tr></table></div>
<p style="color:#70757a;font-size:12px;margin-top:24px">Invitation from <a href="https://calendar.google.example/calendar/" style="color:#70757a">Google Calendar</a><br><br>You are receiving this email because you are an attendee on the event. To stop receiving future updates for this event, decline this event.<br><br>Forwarding this invitation could allow any recipient to send a response to the organizer, be added to the guest list, invite others regardless of their own invitation status, or modify your RSVP. <a href="https://support.google.example/calendar/answer/37135#forwarding">Learn more</a></p>
</td></tr></table></div>"""
ics = """BEGIN:VCALENDAR
PRODID:-//Google Inc//Google Calendar 70.9054//EN
VERSION:2.0
CALSCALE:GREGORIAN
METHOD:REQUEST
BEGIN:VEVENT
DTSTART:20261218T183000Z
DTEND:20261218T191500Z
DTSTAMP:20261217T091400Z
ORGANIZER;CN=Priya Raman:mailto:priya@northwind.example
UID:5t8fgf2bla0vrftnbtr6ohlshg@google.example
ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;CN=alex.morgan@example.com;X-NUM-GUESTS=0:mailto:alex.morgan@example.com
DESCRIPTION:Agenda:\\n- Reading measure (60-80 chars)\\n- Link presentation\\n- Tables in receipts
LOCATION:
SEQUENCE:0
STATUS:CONFIRMED
SUMMARY:Design review: reading column
TRANSP:OPAQUE
END:VEVENT
END:VCALENDAR
"""
inner = MIMEMultipart("alternative")
inner.attach(MIMEText(plain06, "plain", "utf-8"))
inner.attach(MIMEText(html06, "html", "utf-8"))
cal = MIMEText(ics, "calendar", "utf-8")
cal.set_param("method", "REQUEST")
inner.attach(cal)
m = MIMEMultipart("mixed")
m.attach(inner)
att = MIMEBase("application", "ics", name="invite.ics")
att.set_payload(ics.encode())
encoders.encode_base64(att)
att.add_header("Content-Disposition", "attachment", filename="invite.ics")
m.attach(att)
hdr(m, "Priya Raman <priya@northwind.example>", "Invitation: Design review: reading column @ Fri Dec 18, 2026 10:30am - 11:15am (PST) (alex.morgan@example.com)")
write("06-calendar-invite.eml", m)

# ---------------------------------------------------------------------------
# 07 Shipping update (HTML only)
# ---------------------------------------------------------------------------
TRACK = "https://click.parcel.example/ls/click?upn=u001.Qx8Vx2mFh6r0bXr6m2g2bZx0pWl7cGx4ZtB1T2xpY2stcmVkaXJlY3QtdG9rZW4tdGhhdC1pcy1yZWFsbHktbG9uZw-3D-3DkR7f_9mWQx1o4X1J3Z0d2tT9yQ8L6NvA2b3c4d5e6f7g8h9i0j1k2l3m4n5o6p7q8r9s0t1u2v3w4x5y6z7A8B9C0D1E2F3G4H5I6J7K8L9M0N1O2P3Q4R5S6T7U8V9W0X1Y2Z3"
html07 = f"""<html><body bgcolor="#eeeeee"><center>
<table width="600" bgcolor="#ffffff"><tr><td align="center" style="padding:20px"><img src="https://img.shop.example/logo.png" alt="Lumen &amp; Co." width="140" height="40"></td></tr>
<tr><td style="padding:0 30px"><p style="font-size:22px;font-weight:bold;margin:0">Your order is on the way!</p><p>Order <a href="https://shop.example/account/orders/LC-558201">#LC-558201</a> shipped today and should arrive <b>Monday, Dec 21</b>.</p></td></tr>
<tr><td style="padding:10px 30px"><table width="100%"><tr>
<td align="center" width="25%"><img src="https://img.shop.example/step-done.png" width="24" height="24" alt="&#10003;"><br><span style="font-size:12px">Ordered<br>Dec 15</span></td>
<td align="center" width="25%"><img src="https://img.shop.example/step-done.png" width="24" height="24" alt="&#10003;"><br><span style="font-size:12px">Shipped<br>Dec 17</span></td>
<td align="center" width="25%"><img src="https://img.shop.example/step-todo.png" width="24" height="24" alt=""><br><span style="font-size:12px;color:#999">Out for delivery</span></td>
<td align="center" width="25%"><img src="https://img.shop.example/step-todo.png" width="24" height="24" alt=""><br><span style="font-size:12px;color:#999">Delivered</span></td>
</tr></table></td></tr>
<tr><td style="padding:10px 30px">Carrier: <b>ParcelPost</b><br>Tracking number: <span style="font-family:monospace">1Z 999 AA1 01 2345 6784</span></td></tr>
<tr><td align="center" style="padding:20px"><table><tr><td bgcolor="#111111" style="border-radius:24px;padding:12px 32px"><a href="{TRACK}" style="color:#ffffff;font-weight:bold;text-decoration:none;font-size:16px">Track package</a></td></tr></table></td></tr>
<tr><td style="padding:10px 30px"><table width="100%"><tr>
<td width="80"><img src="https://img.shop.example/p/mug.jpg" width="72" height="72" alt="Stoneware mug, sand"></td><td><span style="display:block;font-weight:bold">Stoneware mug</span><span style="display:block;color:#777">Sand &middot; Qty 2</span></td><td align="right">$48.00</td></tr>
<tr><td width="80"><img src="https://img.shop.example/p/lamp.jpg" width="72" height="72" alt="Desk lamp"></td><td><span style="display:block;font-weight:bold">Linen desk lamp</span><span style="display:block;color:#777">Oat &middot; Qty 1</span></td><td align="right">$129.00</td></tr></table></td></tr>
<tr><td style="padding:20px 30px;font-size:12px;color:#777">Shipping to:<br>Alex Morgan<br>12 Example Lane<br>Springfield, ST 00000</td></tr>
<tr><td align="center" style="padding:20px"><a href="https://facebook.example/lumen"><img src="https://img.shop.example/fb.png" width="24" height="24" alt="Facebook"></a>&nbsp;<a href="https://instagram.example/lumen"><img src="https://img.shop.example/ig.png" width="24" height="24" alt="Instagram"></a>&nbsp;<a href="https://pinterest.example/lumen"><img src="https://img.shop.example/pin.png" width="24" height="24" alt="Pinterest"></a>&nbsp;<a href="https://tiktok.example/@lumen"><img src="https://img.shop.example/tt.png" width="24" height="24" alt="TikTok"></a></td></tr>
</table></center></body></html>"""
m = MIMEText(html07, "html", "utf-8")
hdr(m, "Lumen & Co. <orders@shop.example>", "Your order #LC-558201 has shipped")
write("07-shipping-update-html.eml", m)

# ---------------------------------------------------------------------------
# 08 Long plain thread, deep quoting, signatures, disclaimers
# ---------------------------------------------------------------------------
plain08 = """Sounds good -- let's go with option B, but keep the fallback for the
old Exchange server until March.

Jonas, can you own the migration checklist?

Thanks,
Alex

--
Alex Morgan | Platform Lead | Northwind
+1 (415) 555-0100 | alex@northwind.example
https://northwind.example

On Wed, Dec 16, 2026 at 6:02 PM Jonas Weber <jonas@northwind.example> wrote:

> Option B is cheaper in the long run. Numbers below.
>
>   Option A: $4,200/mo, 2 weeks of work
>   Option B: $2,900/mo, 5 weeks of work
>   Break-even: month 14
>
> I would rather not keep the old server alive past Q1 though.
>
> Jonas
>
> Sent from my iPhone
>
> > On 16 Dec 2026, at 17:40, Priya Raman <priya@northwind.example> wrote:
> >
> > Before we decide: has anyone checked whether the old server can relay
> > for the new one during the cutover? If it can, we avoid the DNS dance
> > entirely. I tried last year and it needed a connector that we no
> > longer license, but the licence situation may have changed since.
> >
> > Priya
> >
> > -----Original Message-----
> > From: Alex Morgan <alex@northwind.example>
> > Sent: Wednesday, December 16, 2026 4:15 PM
> > To: Platform Team <platform@northwind.example>
> > Subject: Mail migration: A or B?
> >
> > Team,
> >
> > We need to pick between the two migration plans by Friday. Summary:
> >
> > >>> A: lift and shift, keep everything, pay more.
> > >>> B: rebuild the routing rules, retire the connector, pay less.
> >
> > Details are in the doc: https://docs.northwind.example/d/1q2w3e4r5t6y7u8i9o0p/edit?usp=sharing&ouid=1029384756
> >
> > Alex
> >
> > CONFIDENTIALITY NOTICE: This e-mail message, including any attachments,
> > is for the sole use of the intended recipient(s) and may contain
> > confidential and privileged information. Any unauthorized review, use,
> > disclosure or distribution is prohibited. If you are not the intended
> > recipient, please contact the sender by reply e-mail and destroy all
> > copies of the original message.
"""
m = MIMEText(plain08, "plain", "utf-8")
hdr(m, "Alex Morgan <alex@northwind.example>", "Re: Mail migration: A or B?",
    to="Platform Team <platform@northwind.example>")
write("08-long-plain-thread.eml", m)

# ---------------------------------------------------------------------------
# 09 Forwarded chain (Gmail-style)
# ---------------------------------------------------------------------------
plain09 = """FYI -- see below, the venue changed again.

---------- Forwarded message ---------
From: Jonas Weber <jonas@northwind.example>
Date: Tue, Dec 15, 2026 at 11:02 AM
Subject: Fwd: Offsite logistics
To: Alex Morgan <alex@northwind.example>


Adding Alex.

---------- Forwarded message ---------
From: Events Team <events@venue.example>
Date: Mon, Dec 14, 2026 at 3:47 PM
Subject: Offsite logistics
To: <jonas@northwind.example>


Hello Jonas,

Your booking for 22 guests is confirmed for January 14-15.

Room: Harbour Hall (2nd floor)
Catering: vegetarian lunch, 3 vegan, 1 gluten-free
Parking: 8 spaces reserved, code 4471

Please note the address change: we are now at 400 Pier Street.

Kind regards,
Events Team
"""
html09 = """<div dir="ltr">FYI -- see below, the venue changed again.<br><br><div class="gmail_quote"><div dir="ltr" class="gmail_attr">---------- Forwarded message ---------<br>From: <strong class="gmail_sendername" dir="auto">Jonas Weber</strong> <span dir="auto">&lt;<a href="mailto:jonas@northwind.example">jonas@northwind.example</a>&gt;</span><br>Date: Tue, Dec 15, 2026 at 11:02&#8239;AM<br>Subject: Fwd: Offsite logistics<br>To: Alex Morgan &lt;<a href="mailto:alex@northwind.example">alex@northwind.example</a>&gt;<br></div><br><br><div dir="ltr">Adding Alex.<br><br><div class="gmail_quote"><div dir="ltr" class="gmail_attr">---------- Forwarded message ---------<br>From: <strong class="gmail_sendername" dir="auto">Events Team</strong> <span dir="auto">&lt;<a href="mailto:events@venue.example">events@venue.example</a>&gt;</span><br>Date: Mon, Dec 14, 2026 at 3:47&#8239;PM<br>Subject: Offsite logistics<br>To: &lt;<a href="mailto:jonas@northwind.example">jonas@northwind.example</a>&gt;<br></div><br><br><div><p>Hello Jonas,</p><p>Your booking for 22 guests is confirmed for January 14&ndash;15.</p><table border="1" cellpadding="6" style="border-collapse:collapse"><tr><th align="left">Room</th><td>Harbour Hall (2nd floor)</td></tr><tr><th align="left">Catering</th><td>vegetarian lunch, 3 vegan, 1 gluten-free</td></tr><tr><th align="left">Parking</th><td>8 spaces reserved, code 4471</td></tr></table><p>Please note the address change: we are now at <b>400 Pier Street</b>.</p><p>Kind regards,<br>Events Team</p></div></div></div></div></div>"""
m = alt(plain09, html09)
hdr(m, "Priya Raman <priya@northwind.example>", "Fwd: Fwd: Offsite logistics")
write("09-forwarded-chain.eml", m)
m = MIMEText(html09, "html", "utf-8")
hdr(m, "Priya Raman <priya@northwind.example>", "Fwd: Fwd: Offsite logistics (HTML only)")
write("09b-forwarded-chain-html-only.eml", m)

# ---------------------------------------------------------------------------
# 10 Marketing mail, heavy tables (HTML only)
# ---------------------------------------------------------------------------
def product(name, price_d, price_c, img, url):
    return (f'<td class="col" width="33%" valign="top" style="padding:8px">'
            f'<a href="{url}"><img src="{img}" width="170" height="170" alt="{name}" style="display:block"></a>'
            f'<p style="font-size:14px;margin:8px 0 2px"><a href="{url}" style="color:#111;text-decoration:none">{name}</a></p>'
            f'<p style="font-size:18px;font-weight:bold;margin:0">${price_d}<sup>{price_c}</sup> '
            f'<span style="text-decoration:line-through;color:#999;font-size:13px">${int(price_d)+10}.00</span></p>'
            f'<table><tr><td style="background:#e4002b;border-radius:3px"><a href="{url}&cta=shop" style="color:#fff;display:block;padding:6px 14px;text-decoration:none;font-size:12px;font-weight:bold">SHOP NOW</a></td></tr></table></td>')

R = "https://e.trailhead-outfitters.example/c/eJyNkE1uwzAIhU8T7yrhv_hn4UXbTe9h2Zg4qZIoaVrl-HWWlaoCAt7jwYCEhAI0dlD3gSZwmLA5j8YhkLTOUQ2MYJ5hjM6yBb6Zy3U44Ny8ljj6EASOjeUYrPrFMtl8i94TjeyPw4"
html10 = f"""<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Transitional//EN"><html xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office"><head>
<!--[if gte mso 9]><xml><o:OfficeDocumentSettings><o:PixelsPerInch>96</o:PixelsPerInch></o:OfficeDocumentSettings></xml><![endif]-->
<style type="text/css">@media only screen and (max-width:480px){{.col{{display:block!important;width:100%!important}}}}</style></head>
<body style="margin:0;padding:0" bgcolor="#f2f2f2">
<span style="color:transparent;display:none;height:0;max-height:0;max-width:0;opacity:0;overflow:hidden;mso-hide:all;visibility:hidden;width:0">Up to 40% off winter layers — 48 hours only.</span>
<div style="font-size:1px;line-height:1px;color:#f2f2f2">&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;&#8203;</div>
<center><table width="100%" bgcolor="#f2f2f2" cellpadding="0" cellspacing="0" border="0"><tr><td align="center">
<!--[if (gte mso 9)|(IE)]><table width="600" align="center"><tr><td><![endif]-->
<table width="600" cellpadding="0" cellspacing="0" border="0" bgcolor="#ffffff">
<tr><td align="center" style="padding:6px;font-size:11px;color:#888"><font face="Arial">Having trouble viewing this email? <a href="{R}/view" style="color:#888">View it online</a></font></td></tr>
<tr><td align="center" style="padding:16px"><a href="{R}/home"><img src="https://img.trailhead.example/logo-trailhead.png" width="180" height="48" alt="TRAILHEAD OUTFITTERS" border="0"></a></td></tr>
<tr><td><table width="100%"><tr>
<td align="center" style="font-size:12px;font-weight:bold"><a href="{R}/men" style="color:#111;text-decoration:none">MEN</a></td>
<td align="center" style="font-size:12px;font-weight:bold"><a href="{R}/women" style="color:#111;text-decoration:none">WOMEN</a></td>
<td align="center" style="font-size:12px;font-weight:bold"><a href="{R}/kids" style="color:#111;text-decoration:none">KIDS</a></td>
<td align="center" style="font-size:12px;font-weight:bold"><a href="{R}/gear" style="color:#111;text-decoration:none">GEAR</a></td>
<td align="center" style="font-size:12px;font-weight:bold"><a href="{R}/sale" style="color:#e4002b;text-decoration:none">SALE</a></td>
</tr></table></td></tr>
<tr><td><a href="{R}/hero"><img src="https://img.trailhead.example/hero-winter-1200x800.jpg" width="600" height="400" alt="UP TO 40% OFF WINTER LAYERS. 48 HOURS ONLY. SHOP NOW" border="0" style="display:block"></a></td></tr>
<tr><td align="center" style="padding:24px 32px"><table width="100%"><tr><td align="center" style="font-family:Arial;font-size:30px;line-height:36px;font-weight:900;color:#111">THE COLD IS COMING.<br>BE READY.</td></tr>
<tr><td align="center" style="font-family:Arial;font-size:15px;line-height:22px;color:#444;padding-top:8px">Our warmest jackets, fleeces and base layers are up to 40% off through Sunday. Members get free shipping and free returns on every order.</td></tr></table></td></tr>
<tr><td align="center"><table cellpadding="0" cellspacing="0"><tr><td align="center" bgcolor="#111111" style="border-radius:2px">
<!--[if mso]><v:roundrect xmlns:v="urn:schemas-microsoft-com:vml" href="{R}/shop" style="height:44px;v-text-anchor:middle;width:220px;" arcsize="5%" stroke="f" fillcolor="#111111"><w:anchorlock/><center><![endif]-->
<a href="{R}/shop" style="background:#111;color:#fff;display:inline-block;font-family:Arial;font-size:14px;font-weight:bold;line-height:44px;text-align:center;text-decoration:none;width:220px;-webkit-text-size-adjust:none">SHOP THE SALE &rarr;</a>
<!--[if mso]></center></v:roundrect><![endif]-->
</td></tr></table></td></tr>
<tr><td style="padding:24px 16px 0"><table width="100%" cellpadding="0" cellspacing="0"><tr>
{product("Ridgeline Down Parka", "189", "99", "https://img.trailhead.example/p/parka.jpg", R + "/p/parka?x=1")}
{product("Summit Grid Fleece", "59", "99", "https://img.trailhead.example/p/fleece.jpg", R + "/p/fleece?x=1")}
{product("Merino Base Layer", "44", "50", "https://img.trailhead.example/p/merino.jpg", R + "/p/merino?x=1")}
</tr></table></td></tr>
<tr><td style="padding:32px"><table width="100%" bgcolor="#f7f7f7"><tr>
<td width="50%" style="padding:16px;font-size:13px"><img src="https://img.trailhead.example/i/truck.png" width="32" height="32" alt=""><br><b>FREE SHIPPING</b><br>On orders over $75</td>
<td width="50%" style="padding:16px;font-size:13px"><img src="https://img.trailhead.example/i/return.png" width="32" height="32" alt=""><br><b>FREE RETURNS</b><br>Within 60 days</td></tr></table></td></tr>
<tr><td align="center" style="padding:16px"><a href="{R}/fb"><img src="https://img.trailhead.example/s/fb.png" width="28" height="28" alt="Facebook"></a> <a href="{R}/ig"><img src="https://img.trailhead.example/s/ig.png" width="28" height="28" alt="Instagram"></a> <a href="{R}/yt"><img src="https://img.trailhead.example/s/yt.png" width="28" height="28" alt="YouTube"></a> <a href="{R}/x"><img src="https://img.trailhead.example/s/x.png" width="28" height="28" alt="X"></a></td></tr>
<tr><td align="center" style="padding:16px 32px;font-size:10px;line-height:14px;color:#999">*Offer valid 12/17/2026 12:00 AM PT through 12/20/2026 11:59 PM PT on select styles while supplies last. Not valid on previous purchases or gift cards. Prices as marked. Exclusions apply.<br><br>
You are receiving this email because you signed up at trailhead.example. <a href="{R}/prefs" style="color:#999">Update preferences</a> | <a href="{R}/unsub" style="color:#999">Unsubscribe</a> | <a href="{R}/privacy" style="color:#999">Privacy Policy</a><br><br>Trailhead Outfitters, 800 Summit Ave, Boulder, CO 80302</td></tr>
</table>
<!--[if (gte mso 9)|(IE)]></td></tr></table><![endif]-->
</td></tr></table></center>
<img src="https://e.trailhead-outfitters.example/o/eJyNkE1uwzAIhU8T7yrhv.gif" width="1" height="1" border="0" alt="">
</body></html>"""
m = MIMEText(html10, "html", "utf-8")
hdr(m, "Trailhead Outfitters <deals@e.trailhead.example>", "❄️ Up to 40% off winter layers — 48 hours only")
write("10-marketing-heavy-tables-html.eml", m)

# ---------------------------------------------------------------------------
# 11 German, quoted-printable, plain + html
# ---------------------------------------------------------------------------
plain11 = """Hallo Alex,

vielen Dank für deine schnelle Rückmeldung! Anbei die überarbeitete Gliederung
für den Workshop am Donnerstag. Die Änderungen gegenüber der letzten Fassung:

– Abschnitt 3 („Größenordnungen“) ist jetzt kürzer.
– Die Übung zur Fehleranalyse beginnt erst nach der Mittagspause.
– Für Rückfragen: Straße der Einheit 12, 10115 Berlin, Raum 4.07.

Beste Grüße
Jonas

Am 16.12.2026 um 14:02 schrieb Alex Morgan <alex@northwind.example>:
> Hi Jonas, passt das Datum noch? Ich könnte auch Freitag.
"""
html11 = "<p>" + plain11.replace("\n\n", "</p><p>").replace("\n", "<br>") + "</p>"
m = MIMEMultipart("alternative")
p = MIMEText(plain11, "plain", "utf-8"); p.replace_header("Content-Transfer-Encoding", "quoted-printable") if False else None
m.attach(MIMEText(plain11, "plain", "utf-8"))
m.attach(MIMEText(html11, "html", "utf-8"))
hdr(m, "Jonas Weber <jonas@northwind.example>", "Re: Workshop am Donnerstag – überarbeitete Gliederung")
write("11-german-umlauts.eml", m)

# ---------------------------------------------------------------------------
# 12 Japanese (ISO-2022-JP)
# ---------------------------------------------------------------------------
plain12 = """アレックス様

いつもお世話になっております。株式会社ノースウィンドの田中です。

先日ご相談いただいた件について、見積書を作成いたしました。
内容をご確認のうえ、ご不明な点がございましたらお気軽にお問い合わせください。

・初期費用：１２０，０００円（税別）
・月額費用：　３５，０００円（税別）
・導入期間：約３週間

詳細はこちら：https://northwind.example.jp/quote/2026-1217?lang=ja

何卒よろしくお願い申し上げます。

――――――――――――――――――――
株式会社ノースウィンド　営業部
田中　花子
〒100-0001 東京都千代田区千代田1-1
TEL: 03-0000-0000
――――――――――――――――――――
"""
m = MIMEText(plain12, "plain", "iso-2022-jp")
hdr(m, "=?ISO-2022-JP?B?GyRCRURDZhsoQg==?= <tanaka@northwind.example.jp>", "=?UTF-8?B?44GK6KaL56mN44KK44Gu44GU5qGI5YaF?=")
write("12-japanese-iso2022jp.eml", m)

# ---------------------------------------------------------------------------
# 13 RTL (Arabic + Hebrew) HTML only
# ---------------------------------------------------------------------------
html13 = """<html dir="rtl" lang="ar"><body dir="rtl" style="direction:rtl;text-align:right;font-family:Tahoma,Arial">
<h2>مرحباً أليكس،</h2>
<p>شكراً لتسجيلك في ورشة العمل حول تصميم واجهات البريد الإلكتروني. ستبدأ الجلسة يوم الخميس ١٨ ديسمبر الساعة ١٠:٣٠ صباحاً بتوقيت القاهرة.</p>
<p>رقم الحجز: <b>AB-2291</b> — يرجى إحضار جهاز MacBook مع تثبيت Xcode 17 مسبقاً.</p>
<ul><li>العنوان: ٤٥ شارع النيل، الجيزة</li><li>الهاتف: +20 2 0000 0000</li><li>الموقع: <a href="https://workshop.example/ar/register?id=AB-2291">workshop.example</a></li></ul>
<p>مع أطيب التحيات،<br>فريق الورشة</p>
<hr>
<div dir="rtl" lang="he"><p>שלום אלכס, תודה על ההרשמה! הסדנה תתקיים ביום חמישי בשעה 10:30. מספר ההזמנה שלך הוא AB-2291 ויש להביא מחשב MacBook.</p>
<p>לפרטים נוספים: <a href="https://workshop.example/he">לחצו כאן</a></p></div>
</body></html>"""
m = MIMEText(html13, "html", "utf-8")
hdr(m, "فريق الورشة <workshop@workshop.example>", "تأكيد التسجيل — ورشة العمل AB-2291")
write("13-rtl-arabic-hebrew-html.eml", m)

# ---------------------------------------------------------------------------
# 14 Image-only mail
# ---------------------------------------------------------------------------
html14 = """<html><body style="margin:0"><center>
<a href="https://go.festival.example/tickets?utm_source=email"><img src="https://cdn.festival.example/2027/lineup-part1.jpg" width="600" height="900" border="0" style="display:block"></a>
<a href="https://go.festival.example/tickets?utm_source=email&amp;b=2"><img src="https://cdn.festival.example/2027/lineup-part2.jpg" width="600" height="420" border="0" alt="" style="display:block"></a>
<a href="https://go.festival.example/tickets?utm_source=email&amp;b=3"><img src="https://cdn.festival.example/2027/buy-now.png" width="600" height="120" border="0" alt="Buy tickets" style="display:block"></a>
<img src="https://cdn.festival.example/2027/footer.png" width="600" height="80" alt="Festival 2027 · 3–5 July · Riverside Park">
</center></body></html>"""
m = MIMEText(html14, "html", "utf-8")
hdr(m, "Riverside Festival <hello@festival.example>", "The 2027 line-up is here")
write("14-image-only-html.eml", m)

# ---------------------------------------------------------------------------
# 15 Long URLs and tracking redirects (plain only)
# ---------------------------------------------------------------------------
plain15 = """Hi Alex,

Here are the links from today's call. Sorry, some of them are long.

1. The design doc (Google redirect):
https://www.google.example/url?q=https://docs.northwind.example/document/d/1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789/edit%23heading%3Dh.4k2j3l&sa=D&source=editors&ust=1766012345678901&usg=AOvVaw0abcDEFghiJKLmnopQRstu

2. The dashboard (Outlook SafeLinks):
https://nam12.safelinks.protection.outlook.example/?url=https%3A%2F%2Fgrafana.northwind.example%2Fd%2Fmail-sync%2Fmail-sync-overview%3ForgId%3D1%26from%3Dnow-7d%26to%3Dnow%26var-account%3DAll&data=05%7C02%7Calex%40northwind.example%7C8c1f0a2b3c4d4e5f6a7b8c9d0e1f2a3b%7C72f988bf86f141af91ab2d7cd011db47%7C0%7C0%7C638700000000000000%7CUnknown%7CTWFpbGZsb3d8eyJWIjoiMC4wLjAwMDAiLCJQIjoiV2luMzIiLCJBTiI6Ik1haWwiLCJXVCI6Mn0%3D%7C0%7C%7C%7C&sdata=abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG%3D&reserved=0

3. The vendor page (Proofpoint URL Defense):
https://urldefense.example/v3/__https://vendor.example/pricing/enterprise?plan=annual&seats=50__;!!ABCdef!GhIjKlMnOpQrStUvWxYz0123456789abcdefghijklmnopqrstuvwxyz-ABCDEFG$

4. The recording (a marketing click tracker):
https://click.mlsend.example/link/c/YT0yMjc0MDM5MzkzMzI3MTk2NTI4JmM9ejJ4OSZlPTE3MDUmYj0xNDQ4NjQ3NjQ0JmQ9cDZ3OGM2bg==.WbTzLcSw0oVtRVo_3uvSA5Z0AEHkpvX9BfVf3KZr9-4

5. A URL the sender's client wrapped at 72 columns:
https://wiki.northwind.example/spaces/PLATFORM/pages/229384756/Mail+Migration+
Runbook+2026+Cutover+Plan+and+Rollback

6. In angle brackets: <https://status.northwind.example/incidents/2026-12-17-imap-latency>

7. Bare domain: northwind.example/onboarding and www.northwind.example/help

Thanks,
Priya
"""
m = MIMEText(plain15, "plain", "utf-8")
hdr(m, "Priya Raman <priya@northwind.example>", "Links from today's call")
write("15-long-urls-tracking-plain.eml", m)

# ---------------------------------------------------------------------------
# 16 Mismatched link labels / phishing-shaped (HTML only)
# ---------------------------------------------------------------------------
html16 = """<html><body style="font-family:Arial">
<table width="560" align="center"><tr><td>
<img src="https://secure-paypa1-review.example/logo.png" alt="PayPal" width="100" height="26">
<p style="font-size:18px"><b>Your account access has been limited</b></p>
<p>We noticed unusual activity. Please confirm your details within 24 hours at
<a href="https://secure-paypa1-review.example/signin?session=8f7a6d5c4b3a2918&amp;redirect=%2Faccount%2Fverify%2Fstep-1%3Ftoken%3DeyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ2aWN0aW0ifQ.c2lnbmF0dXJl">https://www.paypal.com/signin</a>.</p>
<table><tr><td style="background:#0070ba;border-radius:20px;padding:10px 24px"><a href="https://secure-paypa1-review.example/verify" style="color:#fff;text-decoration:none"><b>Confirm now</b></a></td></tr></table>
<p>Or copy this link: <a href="https://secure-paypa1-review.example/v">paypal.com/myaccount/security</a></p>
<p>Legit-looking same-site link: <a href="https://www.northwind.example/help">northwind.example/help</a> and a label with spaces <a href="https://evil.example/">Visit paypal.com today</a>.</p>
<p><a href="https://secure-paypa1-review.example/x"><img src="https://secure-paypa1-review.example/button.png" alt="Log in to PayPal"></a></p>
<p style="font-size:11px;color:#999">PayPal Pte. Ltd. &copy; 2026</p>
</td></tr></table></body></html>"""
m = MIMEText(html16, "html", "utf-8")
hdr(m, "PayPal Service <service@secure-paypa1-review.example>", "Action required: your account access has been limited")
write("16-mismatched-links-phishing-html.eml", m)

# ---------------------------------------------------------------------------
# 17 Inline cid images (multipart/related) + attachment
# ---------------------------------------------------------------------------
html17 = """<html><body>
<p>Hi Alex,</p>
<p>Here is the sync latency chart for last week. The spike on Tuesday is the IDLE regression:</p>
<p><img src="cid:chart-latency@northwind.example" width="480" height="240" alt="Sync latency, Dec 7-13"></p>
<p>And the same data per account, without alt text:</p>
<p><img src="cid:chart-accounts@northwind.example" width="480" height="240"></p>
<p>Full report attached.</p>
<p>Priya</p>
<table><tr><td><img src="cid:sig-logo@northwind.example" width="64" height="20" alt="Northwind"></td><td style="font-size:11px;color:#777">Priya Raman &middot; SRE &middot; Northwind</td></tr></table>
</body></html>"""
plain17 = "Hi Alex,\n\nHere is the sync latency chart for last week. The spike on Tuesday is the IDLE regression:\n\n[image: Sync latency, Dec 7-13]\n\nAnd the same data per account, without alt text:\n\n[image: image.png]\n\nFull report attached.\n\nPriya\n\n[image: Northwind]\nPriya Raman · SRE · Northwind\n"
related = MIMEMultipart("related")
related.attach(MIMEText(html17, "html", "utf-8"))
for cid, fn in [("chart-latency@northwind.example", "latency.png"), ("chart-accounts@northwind.example", "image.png"), ("sig-logo@northwind.example", "logo.png")]:
    img = MIMEImage(INLINE_PNGS[cid], "png")
    img.add_header("Content-ID", "<%s>" % cid)
    img.add_header("Content-Disposition", "inline", filename=fn)
    related.attach(img)
altp = MIMEMultipart("alternative")
altp.attach(MIMEText(plain17, "plain", "utf-8"))
altp.attach(related)
m = MIMEMultipart("mixed")
m.attach(altp)
pdf = MIMEBase("application", "pdf", name="sync-report-2026-w50.pdf")
pdf.set_payload(b"%PDF-1.4\n% fictional report\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n")
encoders.encode_base64(pdf)
pdf.add_header("Content-Disposition", "attachment", filename="sync-report-2026-w50.pdf")
m.attach(pdf)
hdr(m, "Priya Raman <priya@northwind.example>", "Sync latency chart (inline images)")
write("17-inline-cid-images.eml", m)
# same, HTML-only related (Apple Mail style without plain)
m2 = MIMEMultipart("mixed")
m2.attach(related)
hdr(m2, "Priya Raman <priya@northwind.example>", "Sync latency chart (HTML only, inline images)")
write("17b-inline-cid-images-html-only.eml", m2)

# ---------------------------------------------------------------------------
# 18 Attachments galore (plain) incl. forwarded message/rfc822
# ---------------------------------------------------------------------------
m = MIMEMultipart("mixed")
m.attach(MIMEText("Hi Alex,\n\nAll the files for the audit are attached: the contract, the budget sheet,\nthe exported logs and the original vendor email.\n\nJonas\n", "plain", "utf-8"))
for name, mt, st, body in [("Northwind – Vendor contract (signed) 2026.pdf", "application", "pdf", b"%PDF-1.4\n%%EOF\n"),
                           ("Budget Q1 2027.xlsx", "application", "vnd.openxmlformats-officedocument.spreadsheetml.sheet", b"PK\x03\x04fake"),
                           ("logs-2026-12-17.zip", "application", "zip", b"PK\x03\x04fake"),
                           ("screenshot 2026-12-17 at 09.12.44.png", "image", "png", PNG)]:
    a = MIMEBase(mt, st, name=name)
    a.set_payload(body)
    encoders.encode_base64(a)
    a.add_header("Content-Disposition", "attachment", filename=("utf-8", "", name))
    m.attach(a)
fwd = MIMEText("Hello Jonas,\n\nPlease find our revised offer below. The price is valid until Jan 31.\n\nRegards,\nVendor Sales\n", "plain", "utf-8")
hdr(fwd, "Vendor Sales <sales@vendor.example>", "Revised offer", to="Jonas Weber <jonas@northwind.example>", date="Mon, 14 Dec 2026 10:00:00 +0000")
inner = MIMEMessage(fwd)
inner.add_header("Content-Disposition", "attachment", filename="Revised offer.eml")
m.attach(inner)
hdr(m, "Jonas Weber <jonas@northwind.example>", "Audit files (5 attachments)")
write("18-attachments-and-forwarded-eml.eml", m)
# a forward-as-attachment WITHOUT a disposition/filename (common from some clients)
m = MIMEMultipart("mixed")
m.attach(MIMEText("See the original below.\n\nJonas\n", "plain", "utf-8"))
m.attach(MIMEMessage(fwd))
hdr(m, "Jonas Weber <jonas@northwind.example>", "Fwd: Revised offer (message/rfc822 inline)")
write("18b-forward-as-inline-rfc822.eml", m)

# ---------------------------------------------------------------------------
# 19 Outlook HTML reply (MsoNormal, border-top divider, no blockquote)
# ---------------------------------------------------------------------------
html19 = """<html xmlns:o="urn:schemas-microsoft-com:office:office"><head><style><!--
p.MsoNormal{margin:0cm;font-size:11.0pt;font-family:"Calibri",sans-serif;}
--></style></head><body lang="EN-US" link="#0563C1" vlink="#954F72"><div class="WordSection1">
<p class="MsoNormal">Hi Alex,<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal">Approved from our side. Two small notes:<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoListParagraph" style="margin-left:36.0pt;text-indent:-18.0pt;mso-list:l0 level1 lfo1"><![if !supportLists]><span style="font-family:Symbol">&middot;<span style="font:7.0pt 'Times New Roman'">&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp; </span></span><![endif]>Please use the PO number 4500012345 on the invoice.<o:p></o:p></p>
<p class="MsoListParagraph" style="margin-left:36.0pt;text-indent:-18.0pt;mso-list:l0 level1 lfo1"><![if !supportLists]><span style="font-family:Symbol">&middot;<span style="font:7.0pt 'Times New Roman'">&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp; </span></span><![endif]>Net 45 instead of net 30.<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal">Best regards,<o:p></o:p></p>
<p class="MsoNormal"><b><span style="color:#1F3864">Henrik Larsen</span></b><o:p></o:p></p>
<p class="MsoNormal"><span style="font-size:9.0pt;color:gray">Procurement Manager | Fabrikam Nordic A/S<o:p></o:p></span></p>
<p class="MsoNormal"><span style="font-size:9.0pt;color:gray">Mobile: +45 00 00 00 00<o:p></o:p></span></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<div style="border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm">
<p class="MsoNormal"><b>From:</b> Alex Morgan &lt;alex@northwind.example&gt; <br><b>Sent:</b> Wednesday, December 16, 2026 4:15 PM<br><b>To:</b> Henrik Larsen &lt;hl@fabrikam.example&gt;<br><b>Subject:</b> Quote 2026-118 for approval<o:p></o:p></p>
</div>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal">Hi Henrik,<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal">Attached is quote 2026-118 for the mail platform migration. The total is EUR 38,400 for the first year, then EUR 21,000 per year for support.<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal">Could you confirm by Friday?<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal">Thanks,<o:p></o:p></p>
<p class="MsoNormal">Alex<o:p></o:p></p>
<p class="MsoNormal"><o:p>&nbsp;</o:p></p>
<p class="MsoNormal"><span style="font-size:8.0pt;color:gray">This email and any files transmitted with it are confidential and intended solely for the use of the individual or entity to whom they are addressed. If you have received this email in error please notify the system manager.<o:p></o:p></span></p>
</div></body></html>"""
m = MIMEText(html19, "html", "utf-8")
hdr(m, "Henrik Larsen <hl@fabrikam.example>", "RE: Quote 2026-118 for approval")
write("19-outlook-html-reply.eml", m)

# ---------------------------------------------------------------------------
# 20 Apple Mail HTML reply with blockquote type=cite
# ---------------------------------------------------------------------------
html20 = """<html><head><meta http-equiv="content-type" content="text/html; charset=utf-8"></head><body style="overflow-wrap: break-word; -webkit-nbsp-mode: space; line-break: after-white-space;">Perfect, thank you! I'll bring the adapters.<div><br></div><div>One question: is the projector HDMI or USB-C?</div><div><br></div><div>— Maya<br id="lineBreakAtBeginningOfMessage"><div><br><blockquote type="cite"><div>On 17 Dec 2026, at 08:30, Jonas Weber &lt;jonas@northwind.example&gt; wrote:</div><br class="Apple-interchange-newline"><div><div>Hi all,<div><br></div><div>Room is booked for Thursday 10:00&ndash;12:00, Harbour Hall.</div><div><br></div><div>Please bring:</div><div><ul class="MailOutline"><li>your laptop</li><li>a charger</li><li>the printed agenda</li></ul></div><div>Coffee will be there.</div><div><br></div><div>Jonas</div></div></div></blockquote></div><br></div></body></html>"""
m = alt("Perfect, thank you! I'll bring the adapters.\n\nOne question: is the projector HDMI or USB-C?\n\n— Maya\n\n> On 17 Dec 2026, at 08:30, Jonas Weber <jonas@northwind.example> wrote:\n> \n> Hi all,\n> \n> Room is booked for Thursday 10:00–12:00, Harbour Hall.\n> \n> Please bring:\n> your laptop\n> a charger\n> the printed agenda\n> Coffee will be there.\n> \n> Jonas\n", html20)
hdr(m, "Maya Okafor <maya@okafor.example>", "Re: Thursday workshop")
write("20-apple-mail-reply.eml", m)
m = MIMEText(html20, "html", "utf-8")
hdr(m, "Maya Okafor <maya@okafor.example>", "Re: Thursday workshop (HTML only)")
write("20b-apple-mail-reply-html-only.eml", m)

# ---------------------------------------------------------------------------
# 21 format=flowed plain text
# ---------------------------------------------------------------------------
flowed = ("Hi Alex, \r\n"
          "\r\n"
          "I read the proposal over the weekend and I have a few thoughts that I \r\n"
          "want to share before Thursday, mostly about the rollout order and the \r\n"
          "way we communicate the change to the support team, who will get the \r\n"
          "first wave of questions. \r\n"
          "\r\n"
          "First, I think we should start with the smallest team rather than the \r\n"
          "largest one. That way we learn cheaply. \r\n"
          "\r\n"
          "> Should we migrate the archive first or last? I lean towards last \r\n"
          "> because nobody reads it. \r\n"
          "\r\n"
          "Last, agreed. \r\n"
          "\r\n"
          "-- \r\n"
          "Maya Okafor \r\n"
          "okafor.example \r\n")
raw21 = ("From: Maya Okafor <maya@okafor.example>\r\nTo: " + ME + "\r\nSubject: Thoughts on the rollout (format=flowed)\r\n"
         "Date: " + DATE + "\r\nMessage-ID: <flowed21@corpus.example>\r\nMIME-Version: 1.0\r\n"
         "Content-Type: text/plain; charset=\"utf-8\"; format=flowed; delsp=no\r\nContent-Transfer-Encoding: 8bit\r\n\r\n" + flowed)
open(os.path.join(OUT, "21-format-flowed-plain.eml"), "wb").write(raw21.encode())

# ---------------------------------------------------------------------------
# 22 Dev mailing list: patch + code
# ---------------------------------------------------------------------------
plain22 = """On Tue, Dec 15, 2026 at 10:22:31PM +0100, Jonas Weber wrote:
> The reader re-shapes every paragraph on resize. Is there a reason we
> do not cache the shaped lines per width?

Yes: we never measured it. Something like this should do:

    struct ShapeCache {
        width: Pixels,
        lines: Vec<ShapedLine>,
    }

    impl ShapeCache {
        fn get(&mut self, width: Pixels) -> &[ShapedLine] {
            if self.width != width { self.rebuild(width) }
            &self.lines
        }
    }

Patch below, untested on Intel.

---
 crates/rumomail-app/src/ui/reader/body.rs | 14 ++++++++++----
 1 file changed, 10 insertions(+), 4 deletions(-)

diff --git a/crates/rumomail-app/src/ui/reader/body.rs b/crates/rumomail-app/src/ui/reader/body.rs
index 3f1c2ab..9d0e771 100644
--- a/crates/rumomail-app/src/ui/reader/body.rs
+++ b/crates/rumomail-app/src/ui/reader/body.rs
@@ -592,7 +592,13 @@ fn render_text(prepared: &PreparedText, id: usize, cx: &App) -> AnyElement {
-    let theme = Theme::get(cx);
+    let theme = Theme::get(cx);
+    if let Some(cached) = CACHE.get(id) {
+        return cached;
+    }
--
2.47.1

_______________________________________________
mailroom-dev mailing list
mailroom-dev@lists.northwind.example
https://lists.northwind.example/mailman/listinfo/mailroom-dev
"""
m = MIMEText(plain22, "plain", "utf-8")
hdr(m, "Maya Okafor <maya@okafor.example>", "Re: [PATCH] reader: cache shaped lines per width",
    to="mailroom-dev@lists.northwind.example")
write("22-dev-list-patch-plain.eml", m)

# ---------------------------------------------------------------------------
# 23 Plain-only text newsletter with markdown-ish structure
# ---------------------------------------------------------------------------
plain23 = """=====================================================================
                      THE WEEKLY TERMINAL  #212
=====================================================================

Hello! This week: a new release of the shell everyone argues about,
three talks worth your time, and a job board.

## TOP STORY

**Shellfish 4.0 ships structured pipelines** [1]
After two years of betas, Shellfish now passes typed records between
commands. Startup is 30% faster.

## TALKS

* "Mail is a database" -- Priya Raman [2]
* "Fonts are hard" -- J. Weber [3]
* "IDLE considered harmful" -- M. Okafor [4]

## JOBS

  Company          Role                     Where
  --------------   ----------------------   ---------
  Northwind        Platform engineer        Remote
  Fabrikam         SRE (on-call 1:6)        Copenhagen
  Lumen & Co.      iOS engineer             Lisbon

---------------------------------------------------------------------
[1] https://shellfish.example/blog/4-0
[2] https://talks.example/2026/mail-is-a-database
[3] https://talks.example/2026/fonts-are-hard
[4] https://talks.example/2026/idle-considered-harmful
---------------------------------------------------------------------
You are receiving this because you subscribed at terminal.example.
Unsubscribe: https://terminal.example/u?e=alex.morgan%40example.com&k=9f8e7d
"""
m = MIMEText(plain23, "plain", "utf-8")
hdr(m, "The Weekly Terminal <editor@terminal.example>", "The Weekly Terminal #212")
write("23-plain-text-newsletter.eml", m)

# ---------------------------------------------------------------------------
# 24 HTML edge cases: sup prices, display:block spans, pre-wrap, bold by style,
#    headings by font-size, li>p, data table, nested lists, definition list
# ---------------------------------------------------------------------------
html24 = """<html><body>
<div style="font-size:26px;font-weight:bold">Monthly statement — December 2026</div>
<p><span style="font-weight:700">Bold via style</span> and <font size="5">big font tag</font> and <span style="font-style:italic">italic via style</span>.</p>
<p>Price with superscript cents: $19<sup>99</sup> /mo. Footnote<sup>1</sup>. H<sub>2</sub>O.</p>
<div><span style="display:block">Order #A-1001</span><span style="display:block">Placed Dec 3</span><span style="display:block">Delivered Dec 7</span></div>
<div><a href="https://acme.example/a" style="display:block">First block link</a><a href="https://acme.example/b" style="display:block">Second block link</a></div>
<div style="white-space:pre-wrap;font-family:monospace">Column A    Column B
--------    --------
apples      12
pears        7</div>
<table border="1" cellpadding="4" style="border-collapse:collapse">
<thead><tr><th>Date</th><th>Description</th><th>Category</th><th align="right">Amount</th></tr></thead>
<tbody>
<tr><td>Dec 01</td><td>Coffee Roasters Ltd — beans, 1 kg</td><td>Groceries</td><td align="right">−€24.90</td></tr>
<tr><td>Dec 03</td><td>Salary December</td><td>Income</td><td align="right">+€4,250.00</td></tr>
<tr><td>Dec 09</td><td>Northwind Cloud, Inc. (invoice 2231-8871, team plan, 5 seats, monthly)</td><td>Software</td><td align="right">−€131.40</td></tr>
</tbody></table>
<ul><li>Level one<ul><li>Level two<ul><li>Level three</li></ul></li></ul></li><li><p>Para one in li</p><p>Para two in same li</p></li></ul>
<ol><li><p>First</p><p>still first</p></li><li>Second</li></ol>
<dl><dt>Term</dt><dd>Definition of the term.</dd></dl>
<p>Inline <code>code()</code>, <kbd>⌘K</kbd>, and a <mark>highlight</mark>.</p>
<p>Text&nbsp;&nbsp;&nbsp;&nbsp;with&nbsp;&nbsp;&nbsp;&nbsp;nbsp&nbsp;&nbsp;alignment.</p>
<p>Line one<br>Line two<br><br>After double break</p>
<p>A very long unbroken token: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</p>
<p>Naked long URL in HTML text: https://example.com/a/really/long/path/that/goes/on/and/on/and/on/forever/and/ever?with=query&amp;params=1&amp;more=2&amp;even=more</p>
<p><a href="https://example.com/x">https://example.com/a/really/long/visible/label/that/is/a/url/and/goes/on/and/on/forever?query=1&amp;q=2</a></p>
</body></html>"""
m = MIMEText(html24, "html", "utf-8")
hdr(m, "Coffee Bank <statements@bank.example>", "HTML edge cases: statement, sup, display:block, pre-wrap")
write("24-html-edge-cases.eml", m)

print("ok")
