#!/usr/bin/env python3
"""Unit tests for build_offline.py link/index rewriting and zip payload.

Run: python3 docs/scripts/test_build_offline.py   (or: python3 -m unittest docs.scripts.test_build_offline)
stdlib only — no extra dependencies.
"""

import base64
import importlib.util
import json
import re
import tempfile
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).resolve().with_name("build_offline.py")


def load_module():
    spec = importlib.util.spec_from_file_location("build_offline", MODULE_PATH)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


STATS = {
    "pages": 0, "css": 0, "js": 0, "img": 0, "icon": 0,
    "search_index": 0, "rel_rewrite": 0, "preload_dropped": 0,
    "stylesheet_links": 0,
}


def fresh_stats():
    return dict(STATS)


class RewriteLinksTest(unittest.TestCase):
    """process_html step-6/6b attribute rewriting."""

    @classmethod
    def setUpClass(cls):
        cls.mod = load_module()
        cls.mod.SITE_PREFIX = "ogsql-parser"

    def process(self, html):
        with tempfile.TemporaryDirectory() as td:
            return self.mod.process_html(html, Path(td), "../../", fresh_stats())

    def test_double_quoted_attr_no_doubled_quote(self):
        out = self.process('<a href="/ogsql-parser/docs/">x</a>')
        self.assertIn('href="../../docs/index.html"', out)
        self.assertNotIn('""', out)

    def test_single_quoted_attr(self):
        out = self.process("<a href='/ogsql-parser/docs/cli/'>x</a>")
        self.assertIn("href='../../docs/cli/index.html'", out)
        self.assertNotIn("''", out)

    def test_unquoted_attr(self):
        out = self.process("<a href=/ogsql-parser/docs/mcp/>x</a>")
        self.assertIn("href=../../docs/mcp/index.html", out)

    def test_anchor_tail_preserved(self):
        out = self.process('<a href="/ogsql-parser/docs/x/#sec">x</a>')
        self.assertIn('href="../../docs/x/index.html#sec"', out)

    def test_protocol_relative_url_untouched(self):
        out = self.process('<a href="//cdn.example.com/lib.js">x</a>')
        self.assertIn('href="//cdn.example.com/lib.js"', out)

    def test_external_https_untouched(self):
        out = self.process('<a href="https://example.com/ext">x</a>')
        self.assertIn('href="https://example.com/ext"', out)

    def test_unprefixed_site_absolute_catchall(self):
        # zh _print pages emit "/zh/docs/x/" without the baseURL prefix
        out = self.process('<a href="/zh/docs/mcp/">x</a>')
        self.assertIn('href="../../zh/docs/mcp/index.html"', out)


class IndexRefRewriteTest(unittest.TestCase):
    """rewrite_index_refs / collect_index_refs on search-index JSON."""

    @classmethod
    def setUpClass(cls):
        cls.mod = load_module()
        cls.mod.SITE_PREFIX = "ogsql-parser"

    def test_refs_become_root_relative_index_html(self):
        index = [
            {"ref": "/ogsql-parser/docs/", "title": "a"},
            {"ref": "/ogsql-parser/docs/cli/", "title": "b"},
            {"ref": "/ogsql-parser/", "title": "c"},
            {"ref": "/ogsql-parser/zh/docs/mcp/", "title": "d"},
        ]
        self.mod.rewrite_index_refs(index)
        self.assertEqual(
            [e["ref"] for e in index],
            ["/docs/index.html", "/docs/cli/index.html", "/index.html", "/zh/docs/mcp/index.html"],
        )

    def test_nested_and_non_ref_fields_untouched(self):
        index = {"pages": [{"ref": "/ogsql-parser/docs/", "url": "/ogsql-parser/docs/"}]}
        self.mod.rewrite_index_refs(index)
        self.assertEqual(index["pages"][0]["ref"], "/docs/index.html")
        self.assertEqual(index["pages"][0]["url"], "/ogsql-parser/docs/")

    def test_collect_index_refs_finds_all(self):
        index = [{"ref": "/a/"}, {"nested": {"ref": "/b/"}}, {"ref": 42}]
        out = []
        self.mod.collect_index_refs(index, out)
        self.assertEqual(out, ["/a/", "/b/"])

    def test_process_html_inlines_rewritten_index(self):
        index = [{"ref": "/ogsql-parser/docs/linter/", "title": "l"}]
        index_path = "/ogsql-parser/offline-search-index.en.abc.json"
        html = f'<html data-td-index-src="{index_path}"></html>'
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            f = root / "offline-search-index.en.abc.json"
            f.write_text(json.dumps(index))
            stats = fresh_stats()
            out = self.mod.process_html(html, root, "../../", stats)
        self.assertEqual(stats["search_index"], 1)
        m = re.search(r'data:application/json;base64,([^"]+)', out)
        decoded = json.loads(base64.b64decode(m.group(1)))
        self.assertEqual(decoded[0]["ref"], "/docs/linter/index.html")


class PayloadFilesTest(unittest.TestCase):
    """payload_files must exclude *.zip so rebuilds don't embed old archives."""

    def test_zip_files_skipped_and_counted(self):
        mod = load_module()
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "index.html").write_text("x")
            (root / "css").mkdir()
            (root / "css" / "a.css").write_text("y")
            (root / "old.zip").write_bytes(b"PK")
            (root / "nested").mkdir()
            (root / "nested" / "b.zip").write_bytes(b"PK")
            files, skipped = mod.payload_files(root)
        names = {f.name for f in files}
        self.assertEqual(names, {"index.html", "a.css"})
        self.assertEqual(skipped, 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)
