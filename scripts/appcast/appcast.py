#!/usr/bin/env python3
"""Add (or replace) one release in a Sparkle appcast.

    appcast.py --appcast appcast.xml --version 0.2.1 --build 201 \
        --url https://github.com/.../RumoMail-0.2.1.zip --length 12345 \
        --signature <EdDSA base64 from sign_update> \
        [--min-system 13.0] [--notes-file notes.md] [--full-notes-url https://...] \
        [--notes-url https://...] [--title RumoMail] [--link https://github.com/...] \
        [--pub-date "RFC 2822 date"]

--notes-file is a small Markdown file (headings "#"/"##"/"###", "- " bullets,
paragraphs); it becomes the item's <description> HTML, which Sparkle shows
in its update window. Everything is HTML-escaped; no raw HTML passes
through.

Creates the feed if it does not exist. Items are keyed by
sparkle:version (the build number): the same build is replaced, never
duplicated; newest build first. Only the standard library is used, and the
script never touches the network or the signing key: the signature is
produced by vendor/sparkle/bin/sign_update and passed in.
"""

import argparse
import email.utils
import html
import os
import sys
import xml.etree.ElementTree as ET

SPARKLE_NS = "http://www.andymatuschak.org/xml-namespaces/sparkle"
DC_NS = "http://purl.org/dc/elements/1.1/"
ET.register_namespace("sparkle", SPARKLE_NS)
ET.register_namespace("dc", DC_NS)


def sp(tag):
    return "{%s}%s" % (SPARKLE_NS, tag)


def build_key(item):
    node = item.find(sp("version"))
    if node is None or not (node.text or "").strip():
        enc = item.find("enclosure")
        text = enc.get(sp("version"), "0") if enc is not None else "0"
    else:
        text = node.text.strip()
    parts = []
    for p in text.split("."):
        parts.append(int(p) if p.isdigit() else 0)
    return parts


def markdown_to_html(text):
    out, in_list = [], False
    for raw in text.splitlines():
        line = raw.rstrip()
        bullet = line.lstrip().startswith(("- ", "* "))
        if in_list and not bullet:
            out.append("</ul>")
            in_list = False
        if not line.strip():
            continue
        if bullet:
            if not in_list:
                out.append("<ul>")
                in_list = True
            out.append("<li>%s</li>" % html.escape(line.lstrip()[2:].strip()))
        elif line.startswith("#"):
            level = min(len(line) - len(line.lstrip("#")) + 1, 4)
            out.append("<h%d>%s</h%d>" % (level, html.escape(line.lstrip("#").strip()), level))
        else:
            out.append("<p>%s</p>" % html.escape(line.strip()))
    if in_list:
        out.append("</ul>")
    return "\n".join(out)


def main(argv):
    ap = argparse.ArgumentParser()
    ap.add_argument("--appcast", required=True)
    ap.add_argument("--version", required=True, help="CFBundleShortVersionString")
    ap.add_argument("--build", required=True, help="CFBundleVersion (sparkle:version)")
    ap.add_argument("--url", required=True)
    ap.add_argument("--length", required=True, type=int)
    ap.add_argument("--signature", required=True, help="sparkle:edSignature")
    ap.add_argument("--min-system", default="13.0")
    ap.add_argument("--notes-url")
    ap.add_argument("--notes-file")
    ap.add_argument("--full-notes-url")
    ap.add_argument("--title", default="RumoMail")
    ap.add_argument("--link", default="https://github.com/PandelisZ/rumomail")
    ap.add_argument("--pub-date")
    args = ap.parse_args(argv)

    for value, name in ((args.url, "--url"), (args.notes_url, "--notes-url"),
                        (args.full_notes_url, "--full-notes-url")):
        if value and not (value.startswith("https://") or value.startswith("http://127.0.0.1")):
            print("appcast.py: %s must be https (or http://127.0.0.1 for local tests)" % name, file=sys.stderr)
            return 2
    if args.length <= 0:
        print("appcast.py: --length must be positive", file=sys.stderr)
        return 2

    if os.path.exists(args.appcast):
        tree = ET.parse(args.appcast)
        rss = tree.getroot()
        channel = rss.find("channel")
    else:
        rss = ET.Element("rss", {"version": "2.0"})
        channel = ET.SubElement(rss, "channel")
        ET.SubElement(channel, "title").text = args.title
        ET.SubElement(channel, "link").text = args.link
        ET.SubElement(channel, "description").text = "Updates for %s" % args.title
        ET.SubElement(channel, "language").text = "en"
        tree = ET.ElementTree(rss)
    if channel is None:
        print("appcast.py: %s has no <channel>" % args.appcast, file=sys.stderr)
        return 1

    for item in list(channel.findall("item")):
        if build_key(item) == build_key_for(args.build):
            channel.remove(item)

    item = ET.Element("item")
    ET.SubElement(item, "title").text = "Version %s" % args.version
    ET.SubElement(item, "pubDate").text = args.pub_date or email.utils.formatdate(usegmt=True)
    ET.SubElement(item, sp("version")).text = args.build
    ET.SubElement(item, sp("shortVersionString")).text = args.version
    ET.SubElement(item, sp("minimumSystemVersion")).text = args.min_system
    if args.notes_file:
        with open(args.notes_file, encoding="utf-8") as f:
            ET.SubElement(item, "description").text = markdown_to_html(f.read())
    if args.notes_url:
        ET.SubElement(item, sp("releaseNotesLink")).text = args.notes_url
    if args.full_notes_url:
        ET.SubElement(item, sp("fullReleaseNotesLink")).text = args.full_notes_url
    ET.SubElement(item, "enclosure", {
        "url": args.url,
        "length": str(args.length),
        "type": "application/octet-stream",
        sp("edSignature"): args.signature,
    })

    items = channel.findall("item") + [item]
    for old in channel.findall("item"):
        channel.remove(old)
    items.sort(key=build_key, reverse=True)
    for it in items:
        channel.append(it)

    ET.indent(tree, space="  ")
    tmp = args.appcast + ".tmp"
    tree.write(tmp, encoding="utf-8", xml_declaration=True)
    with open(tmp, "a", encoding="utf-8") as f:
        f.write("\n")
    os.replace(tmp, args.appcast)
    return 0


def build_key_for(build):
    return [int(p) if p.isdigit() else 0 for p in build.split(".")]


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
