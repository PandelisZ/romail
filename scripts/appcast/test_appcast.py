#!/usr/bin/env python3
"""python3 scripts/appcast/test_appcast.py"""

import unittest

from appcast import markdown_to_html


class Notes(unittest.TestCase):
    def check(self, markdown, expected):
        self.assertEqual(markdown_to_html(markdown), expected)

    def test_what_release_notes_use(self):
        self.check(
            "# New\n\n- **Channels learn.** Use **Edit\n  Channel…** or `a **b**`.\n- Two\n\nSee\n[more](https://x.y/z).",
            "<h2>New</h2>\n<ul>\n<li><strong>Channels learn.</strong> Use <strong>Edit Channel…</strong> or "
            "<code>a **b**</code>.</li>\n<li>Two</li>\n</ul>\n<p>See <a href=\"https://x.y/z\">more</a>.</p>",
        )

    def test_what_is_not_markup_stays(self):
        self.check("2 * 3 * 4 and #general", "<p>2 * 3 * 4 and #general</p>")
        self.check("#general is a channel", "<p>#general is a channel</p>")

    def test_no_html_gets_through(self):
        self.check("**<b>** [x](javascript:alert)", "<p><strong>&lt;b&gt;</strong> [x](javascript:alert)</p>")


if __name__ == "__main__":
    unittest.main()
