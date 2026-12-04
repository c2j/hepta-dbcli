#!/usr/bin/env python3
"""Build a self-contained offline bundle from the Hugo output.

Reads the generated site (docs/public), produces a copy in which every page
is standalone under file://:

- <link rel=stylesheet> CSS is inlined into <style>; url() font refs are
  rewritten to depth-correct relative paths (webfonts stay bundle files)
- <script src> JS is inlined; src/integrity/crossorigin are dropped
- <img src> and favicon <link> hrefs become data URIs
- the client-side search index attribute (data-td-index-src) becomes a
  data: URI so fetch() keeps working on file:// pages
- remaining site-absolute hrefs/srcs (baseURL + "/...") are rewritten to
  depth-correct relative paths

The result is zipped into public/ so the deployed site serves the download
directly (the navbar "Offline docs" menu item links to it).

stdlib only (CI: ubuntu python3). Usage:
    python3 scripts/build_offline.py --public-dir public --zip-name codeweb-docs-offline.zip
"""

import argparse
import base64
import re
import shutil
import tempfile
import zipfile
from pathlib import Path
from typing import Optional

MIME = {
    ".css": "text/css",
    ".js": "text/javascript",
    ".mjs": "text/javascript",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".gif": "image/gif",
    ".webp": "image/webp",
    ".ico": "image/x-icon",
    ".json": "application/json",
    ".woff": "font/woff",
    ".woff2": "font/woff2",
    ".ttf": "font/ttf",
}

ATTR_VALUE = r'(?:"(?P<dq>[^"]*)"|\'(?P<sq>[^\']*)\'|(?P<uq>[^\s>]+))'

# BaseURL path prefix (e.g. "codeweb" for https://c2j.github.io/codeweb/).
# Attribute URLs look like /codeweb/css/x.css while the files sit at the
# bundle root, so the prefix must be stripped before resolving. Set by main().
SITE_PREFIX = ""


def attr_map(attr_string: str) -> dict:
    """Parse an attribute string from minified HTML into a dict."""
    out = {}
    for m in re.finditer(r'([a-zA-Z:@_][-\w:.@_]*)\s*=\s*(' + ATTR_VALUE + r')', attr_string):
        val = next(g for g in (m.group("dq"), m.group("sq"), m.group("uq")) if g is not None)
        out[m.group(1)] = val
    return out


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def data_uri(path: Path) -> str:
    mime = MIME.get(path.suffix.lower(), "application/octet-stream")
    return "data:{};base64,{}".format(mime, base64.b64encode(path.read_bytes()).decode("ascii"))


def bundle_file(root: Path, site_path: str) -> Optional[Path]:
    """Resolve a site-absolute path (/PREFIX/x or /x) against the bundle root."""
    p = site_path.lstrip("/")
    if SITE_PREFIX and (p == SITE_PREFIX or p.startswith(SITE_PREFIX + "/")):
        p = p[len(SITE_PREFIX) + 1:] if len(p) > len(SITE_PREFIX) else ""
    f = root / p
    return f if f.is_file() else None


def detect_site_prefix(root: Path) -> str:
    """Guess the baseURL path prefix from the generated root page."""
    html = read_text(root / "index.html")
    counts = {}
    for m in re.finditer(r'=(?!["\'])(/([A-Za-z0-9_.-]+)/)', html):
        seg = m.group(2)
        counts[seg] = counts.get(seg, 0) + 1
    for seg, _n in sorted(counts.items(), key=lambda kv: -kv[1]):
        # the URL prefix must not collide with a real directory at bundle root
        if not (root / seg).is_dir():
            return seg
    return ""


def rewrite_css(css: str, prefix: str) -> str:
    # CSS files live in <root>/css/, so url(../x) resolves to <root>/x on the
    # original site. Inlined into a page at depth d, root becomes `prefix`.
    css = re.sub(r'url\(\s*(["\']?)\.\./', r"url(\g<1>" + prefix, css)
    css = re.sub(r'url\(\s*(["\']?)' + re.escape(prefix.rstrip("/") + "/"), r"url(\g<1>" + prefix, css)
    return css


def process_html(html: str, root: Path, prefix: str, stats: dict) -> str:
    base = prefix  # e.g. "../../" — appends directly after "href=" etc.

    # 1. search index attribute -> data: URI (fetch() works on file://)
    def sub_search_index(m):
        path = next(g for g in (m.group("dq"), m.group("sq"), m.group("uq")) if g is not None)
        f = bundle_file(root, path)
        if f is None:
            return m.group(0)
        stats["search_index"] += 1
        return m.group("attr") + '"data:application/json;base64,' + base64.b64encode(f.read_bytes()).decode("ascii") + '"'

    html = re.sub(
        r'(?P<attr>data-td-index-src=)' + ATTR_VALUE,
        lambda m: sub_search_index(m),
        html,
    )

    # 2. inline stylesheet links
    def sub_stylesheet(m):
        attrs = m.group("attrs")
        amap = attr_map(attrs)
        href = amap.get("href", "")
        if "stylesheet" not in amap.get("rel", ""):
            return m.group(0)
        f = bundle_file(root, href)
        if f is None:
            return m.group(0)
        stats["css"] += 1
        css = rewrite_css(read_text(f), prefix)
        keep = ""
        if "media" in amap:
            keep = " media=" + amap["media"]
        return "<style" + keep + ">" + css + "</style>"

    html = re.sub(r"<link\b(?P<attrs>[^>]*)>", sub_stylesheet, html)

    # 2b. preload hints: css/js payloads are inlined, so drop those tags;
    # other preloads (e.g. fonts) keep pointing at bundle files but must
    # lose integrity/crossorigin (they break CORS on file://)
    def sub_preload(m):
        attrs = m.group("attrs")
        amap = attr_map(attrs)
        if amap.get("rel", "") != "preload":
            return m.group(0)
        f = bundle_file(root, amap.get("href", ""))
        if f is not None and f.suffix.lower() in (".css", ".js"):
            stats["preload_dropped"] += 1
            return ""
        new_attrs = attrs
        for name in ("integrity", "crossorigin"):
            new_attrs = re.sub(r'\s*' + name + r'\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s>]+)', "", new_attrs)
        return "<link" + new_attrs + ">"

    html = re.sub(r"<link\b(?P<attrs>[^>]*)>", sub_preload, html)

    # 3. inline external scripts
    def sub_script(m):
        attrs, _body = m.group("attrs"), m.group("body")
        if "src=" not in attrs:
            return m.group(0)
        amap = attr_map(attrs)
        src = amap.get("src", "")
        f = bundle_file(root, src)
        if f is None:
            return m.group(0)
        stats["js"] += 1
        keep_attrs = attrs
        for name in ("src", "integrity", "crossorigin"):
            keep_attrs = re.sub(r'\s*' + name + r'\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s>]+)', "", keep_attrs)
        return "<script" + keep_attrs + ">" + read_text(f) + "</script>"

    html = re.sub(r"<script\b(?P<attrs>[^>]*)>(?P<body>.*?)</script>", sub_script, html, flags=re.S)

    # 4. inline <img src>
    def sub_img(m):
        attrs = m.group("attrs")
        amap = attr_map(attrs)
        src = amap.get("src", "")
        f = bundle_file(root, src)
        if f is None:
            return m.group(0)
        stats["img"] += 1
        new_attrs = re.sub(r'\s*src\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s>]+)', "", attrs)
        return "<img" + new_attrs + ' src="' + data_uri(f) + '">'

    html = re.sub(r"<img\b(?P<attrs>[^>]*)>", sub_img, html)

    # 5. inline favicon-ish <link href> (icon / apple-touch-icon / manifest icon sizes)
    def sub_icon_link(m):
        attrs = m.group("attrs")
        amap = attr_map(attrs)
        rel = amap.get("rel", "")
        href = amap.get("href", "")
        if not href.startswith("/") or not re.search(r"icon", rel, re.I):
            return m.group(0)
        f = bundle_file(root, href)
        if f is None or f.stat().st_size > 256 * 1024:
            return m.group(0)
        stats["icon"] += 1
        new_attrs = re.sub(r'\s*href\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s>]+)', "", attrs)
        return "<link" + new_attrs + ' href="' + data_uri(f) + '">'

    html = re.sub(r"<link\b(?P<attrs>[^>]*)>", sub_icon_link, html)

    # 6. remaining site-absolute hrefs/srcs -> depth-relative.
    # NOTE: the original closing quote is consumed by the regex and NOT
    # re-emitted — re-adding it produced href="..."​" double quotes.
    def rewrite_abs(attr, q, path, prefixed):
        # step 6b regex consumes the leading "/", so a path that still
        # starts with "/" is a protocol-relative URL (//host/...) — restore
        if path.startswith("/"):
            return None
        p = path
        if prefixed and SITE_PREFIX and (p == SITE_PREFIX or p.startswith(SITE_PREFIX + "/")):
            p = p[len(SITE_PREFIX):].lstrip("/")
        if attr.strip() == "href":
            if "#" in p:
                p, tail = p.split("#", 1)
                tail = "#" + tail
            else:
                p, tail = p, ""
            if p == "" or p.endswith("/"):
                p += "index.html"
            p += tail
        stats["rel_rewrite"] += 1
        return attr + "=" + q + base + p + q

    def make_sub(prefixed):
        def sub(m):
            r = rewrite_abs(m.group("attr"), m.group("q") or "", m.group("path"), prefixed)
            return r if r is not None else m.group(0)
        return sub

    lead = r"=(?P<q>[\"']?)/" + (re.escape(SITE_PREFIX) + r"/" if SITE_PREFIX else "")
    path_pat = r"(?P<path>[^\"'>\s]*)(?:[\"'])?"
    html = re.sub(r"(?P<attr>\b(?:href|src|poster)\s*)" + lead + path_pat, make_sub(prefixed=True), html)
    html = re.sub(r"(?P<attr>\bdata-td-[a-z-]+src\s*)" + lead + path_pat, make_sub(prefixed=True), html)

    # 6b. catch-all: remaining site-absolute refs that do NOT carry the
    # baseURL path prefix (e.g. "/zh/docs/x" links emitted by the print
    # layout) still point inside the bundle — resolve them against the
    # bundle root the same way
    html = re.sub(
        r"(?P<attr>\b(?:href|src|poster|data-td-[a-z-]+src)\s*)=(?P<q>[\"']?)/(?P<path>[^\"'>\s]*)(?:[\"'])?",
        make_sub(prefixed=False),
        html,
    )

    # 7. safety: no surviving link/script may carry integrity/crossorigin —
    # they only make sense for fetched bytes and fail CORS on file://
    html = re.sub(r'(<(?:link|script)\b[^>]*?)\s+integrity\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s>]+)', r"\1", html)
    html = re.sub(r'(<(?:link|script)\b[^>]*?)\s+crossorigin\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s>]+)', r"\1", html)
    return html


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--public-dir", default="public", help="Hugo output dir (also where the zip is written)")
    ap.add_argument("--zip-name", default="codeweb-docs-offline.zip", help="zip file name inside public-dir")
    ap.add_argument(
        "--site-prefix",
        default="",
        help="baseURL path prefix (e.g. codeweb for https://c2j.github.io/codeweb/); auto-detected if omitted",
    )
    args = ap.parse_args()

    global SITE_PREFIX
    public = Path(args.public_dir).resolve()
    SITE_PREFIX = args.site_prefix or detect_site_prefix(public)
    if not (public / "index.html").is_file():
        raise SystemExit(f"no index.html under {public}; build the site first")

    work = Path(tempfile.mkdtemp(prefix="codeweb-offline-"))
    bundle = work / "site"
    shutil.copytree(public, bundle, ignore=shutil.ignore_patterns(args.zip_name))

    stats = {"pages": 0, "css": 0, "js": 0, "img": 0, "icon": 0, "search_index": 0, "rel_rewrite": 0, "preload_dropped": 0}
    html_files = sorted(bundle.rglob("*.html"))
    for page in html_files:
        rel = page.relative_to(bundle)
        depth = len(rel.parent.parts) if str(rel.parent) != "." else 0
        prefix = "../" * depth
        html = read_text(page)
        html = process_html(html, bundle, prefix, stats)
        page.write_text(html, encoding="utf-8")
        stats["pages"] += 1

    readme = bundle / "README.txt"
    readme.write_text(
        "codeweb 文档离线包 / codeweb docs offline bundle\n"
        "\n"
        "中文:直接双击 index.html 即可阅读,无需服务器,站内搜索也可用。\n"
        "如浏览器限制 file:// 页面,可执行 python3 -m http.server 8000 后访问\n"
        "http://localhost:8000/ 。\n"
        "\n"
        "English: open index.html in any browser; no server needed, in-page\n"
        "search works offline too. If your browser restricts file:// pages,\n"
        "run: python3 -m http.server 8000  then browse http://localhost:8000/\n"
        "\n"
        "Online version: https://c2j.github.io/codeweb/\n",
        encoding="utf-8",
    )

    zip_path = public / args.zip_name
    with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for f in sorted(bundle.rglob("*")):
            if f.is_file():
                arc = f.relative_to(bundle)
                info = zipfile.ZipInfo(str(arc), date_time=(1980, 1, 1, 0, 0, 0))
                info.compress_type = zipfile.ZIP_DEFLATED
                info.external_attr = 0o644 << 16
                zf.writestr(info, f.read_bytes())

    # audit: no bare site-absolute refs may remain in attribute values
    leftovers = []
    for page in html_files:
        text = read_text(page)
        for m in re.finditer(r"\b(?:href|src|data-td-[a-z-]+src)\s*=\s*[\"']?/(?!/)", text):
            leftovers.append((page.relative_to(bundle), m.group(0)))
    if leftovers:
        for p, frag in leftovers[:10]:
            print(f"  LEFTOVER {p}: {frag}")
        raise SystemExit(f"{len(leftovers)} site-absolute refs survived inlining")

    size_mb = zip_path.stat().st_size / 1e6
    print(
        "offline bundle: {pages} pages, css={css} js={js} img={img} icon={icon} "
        "search={search_index} rel-rewrites={rel_rewrite} preload-dropped={preload_dropped}; "
        "zip {size:.1f} MB -> {zip}".format(
            size=size_mb, zip=zip_path, **stats
        )
    )
    shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
