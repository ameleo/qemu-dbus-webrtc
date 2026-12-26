# SPDX-License-Identifier: MPL-2.0
"""MkDocs hooks: links to the repository's files outside docs/ (sources, packaging, the proto)
point to them on GitHub, so that the pages keep linking to what they name; those to README.md and
ARCHITECTURE.md, which the site includes, point to their pages. The sitemap is also published under
a second name, for Google Search Console."""

import os
import re
import shutil

REPO = "https://github.com/ameleo/qemu-dbus-webrtc"
# The files outside docs/ that the site has pages for.
PAGES = {"README.md": "index.md", "ARCHITECTURE.md": "architecture.md"}
# Search Console often reports "Couldn't fetch" for a sitemap.xml on GitHub Pages, though it is served
# correctly; the same file under another name was read
# (https://github.com/orgs/community/discussions/199426).
SITEMAP_COPY = "sitemap-qdw.xml"
LINK = re.compile(r"(\]\()([^)\s#]+)(#[^)\s]*)?(\))")


def on_page_markdown(markdown, page, config, files):
    docs = os.path.abspath(config["docs_dir"])
    root = os.path.dirname(docs)
    here = os.path.dirname(os.path.join(docs, page.file.src_path))

    def fix(match):
        target = match.group(2)
        if "://" in target or target.startswith(("mailto:", "/")):
            return match.group(0)
        path = os.path.normpath(os.path.join(here, target))
        if path == docs or path.startswith(docs + os.sep):
            return match.group(0)
        rel = os.path.relpath(path, root)
        if rel.startswith(".."):
            return match.group(0)
        anchor = match.group(3) or ""
        if rel in PAGES:
            page_path = os.path.relpath(os.path.join(docs, PAGES[rel]), here)
            return f"{match.group(1)}{page_path}{anchor}{match.group(4)}"
        kind = "tree" if os.path.isdir(path) else "blob"
        return f"{match.group(1)}{REPO}/{kind}/main/{rel}{anchor}{match.group(4)}"

    return LINK.sub(fix, markdown)


def on_post_build(config):
    site = config["site_dir"]
    shutil.copyfile(os.path.join(site, "sitemap.xml"), os.path.join(site, SITEMAP_COPY))
