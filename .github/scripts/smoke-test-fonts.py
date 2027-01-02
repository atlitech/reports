#!/usr/bin/env python3
"""Checks in the PDFs of a running server that names in every supported script print, and not as empty boxes.

smoke-test-rust-image.sh runs it against the image. By hand, against any server that needs no credentials:

    python3 .github/scripts/smoke-test-fonts.py http://localhost:8080

Each case below is a page of its own. It reads from the PDF which font shows which glyphs on that page, and expects the
named font and no other, its own bold, no glyph 0 (the box), and the text itself, so that it can be searched and copied.
docs/engine/server.md says how to add a script.
"""
import json
import re
import sys
import unicodedata
import urllib.error
import urllib.request
import zlib

# What it is, its language, a made-up name, and the font.
NAMES = [
    ("Latin", "en", "Anna Óskarsdóttir", "LiberationSans"),
    ("Vietnamese", "vi", "Nguyễn Thị Mẫu", "LiberationSans"),
    ("Cyrillic", "ru", "Иван Примеров", "LiberationSans"),
    ("Greek", "el", "Μαρία Παράδειγμα", "LiberationSans"),
    ("Hebrew", "he", "דנה לדוגמה", "LiberationSans"),
    ("Chinese, simplified", "zh-Hans", "张伟明", "NotoSansCJKsc"),
    ("Chinese, traditional", "zh-Hant", "陳美玲", "NotoSansCJKtc"),
    ("Japanese", "ja", "山田さくらタロウ", "NotoSansCJKjp"),
    ("Korean", "ko", "김민수", "NotoSansCJKkr"),
    ("Arabic", "ar", "ليلى حسن", "NotoSansArabic"),
    ("Persian", "fa", "پریسا گلکار", "NotoSansArabic"),
    ("Urdu", "ur", "عائشہ ٹیپو", "NotoSansArabic"),
    ("Hindi", "hi", "प्रिया शर्मा", "NotoSansDevanagari"),
    ("Bengali", "bn", "অর্ণব চৌধুরী", "NotoSansBengali"),
    ("Punjabi", "pa", "ਗੁਰਪ੍ਰੀਤ ਸਿੰਘ", "NotoSansGurmukhi"),
    ("Gujarati", "gu", "પ્રિયા પટેલ", "NotoSansGujarati"),
    ("Odia", "or", "ସୁନିତା ଦାସ", "NotoSansOriya"),
    ("Tamil", "ta", "கவிதா முருகன்", "NotoSansTamil"),
    ("Telugu", "te", "లక్ష్మి రావు", "NotoSansTelugu"),
    ("Kannada", "kn", "ಕಾವ್ಯ ಗೌಡ", "NotoSansKannada"),
    ("Malayalam", "ml", "അനിത നായർ", "NotoSansMalayalam"),
    ("Sinhala", "si", "නිමල් පෙරේරා", "NotoSansSinhala"),
    ("Thai", "th", "สมชาย ใจดี", "NotoSansThai"),
    ("Lao", "lo", "ສົມສັກ ແກ້ວ", "NotoSansLao"),
    ("Khmer", "km", "សុខា ចាន់", "NotoSansKhmer"),
    ("Burmese", "my", "အောင်မြင့်", "NotoSansMyanmar"),
    ("Armenian", "hy", "Անի Պետրոսյան", "NotoSansArmenian"),
    ("Georgian", "ka", "ნინო ბერიძე", "NotoSansGeorgian"),
    ("Amharic", "am", "ሰላም ተስፋዬ", "NotoSansEthiopic"),
    ("Dhivehi", "dv", "އަހުމަދު", "NotoSansThaana"),
]
# 直 looks different in Chinese and Japanese. The language decides, and Simplified Chinese where it does not.
LANGUAGES = {
    "NotoSansCJKsc": ["", "en", "zh", "zh-CN", "zh-Hans-SG"],
    "NotoSansCJKtc": ["zh-TW", "zh-Hant-TW"],
    "NotoSansCJKhk": ["zh-HK", "zh-Hant-HK", "zh-MO"],
    "NotoSansCJKjp": ["ja-JP"],
    "NotoSansCJKkr": ["ko-KR"],
}


class Pdf:
    """As much of a PDF as Chrome writes: numbered objects, streams that are deflated, and text with glyph numbers."""

    def __init__(self, data):
        self.objects, self.cache = {}, {}
        for start in re.finditer(rb"(?:^|\n)(\d+) 0 obj\s", data):
            head = data[start.end():data.index(b"endobj", start.end())]
            stream, content = re.search(rb"stream\r?\n", head), None
            if stream:
                head = head[:stream.start()]
                begin = start.end() + stream.end()
                content = data[begin:begin + int(re.search(rb"/Length (\d+)", head)[1])]
                if b"/FlateDecode" in head:
                    content = zlib.decompress(content)
            self.objects[int(start[1])] = head, content

    def pages(self):
        """What each page shows but for spaces: runs of (x, font, glyphs, texts), from left to right."""
        root = next(head for head, _ in self.objects.values() if re.search(rb"/Type\s*/Catalog", head))
        return [self.runs(page) for page in self.leaves(int(re.search(rb"/Pages (\d+)", root)[1]))]

    def leaves(self, number):
        head = self.objects[number][0]
        kids = re.search(rb"/Kids\s*\[(.*?)\]", head, re.S)
        if not kids:
            return [head]
        return [page for kid in re.findall(rb"(\d+) 0 R", kids[1]) for page in self.leaves(int(kid))]

    def runs(self, page):
        resources = re.search(rb"/Resources (\d+) 0 R", page)
        fonts = re.search(rb"/Font\s*<<(.*?)>>", self.objects[int(resources[1])][0] if resources else page, re.S)
        names = {name: int(number) for name, number in re.findall(rb"/(\w+) (\d+) 0 R", fonts[1] if fonts else b"")}
        content = b"\n".join(self.objects[int(number)][1] for number in
                             re.findall(rb"(\d+) 0 R", re.search(rb"/Contents\s*(\[.*?\]|\d+ 0 R)", page, re.S)[1]))
        runs, x, font = [], 0.0, None
        number = rb"[-+.\d]+"
        for operation in re.finditer(rb"/(?P<font>\w+) " + number + rb" Tf|(?P<matrix>(?:" + number + rb"\s+){6})Tm"
                                     rb"|(?P<move>" + number + rb") " + number + rb" T[dD]"
                                     rb"|(?P<shown>\[[^\]]*\]\s*TJ|<[\da-fA-F\s]*>\s*Tj)", content):
            if operation["font"]:
                font = names[operation["font"]]
            elif operation["matrix"]:
                x = float(operation["matrix"].split()[4])
            elif operation["move"]:
                x += float(operation["move"])
            else:
                name, width, texts = self.font(font)
                codes = b"".join(bytes.fromhex(part.decode()) for part in re.findall(rb"<([\da-fA-F\s]*)>", operation["shown"]))
                glyphs = [int.from_bytes(codes[at:at + width], "big") for at in range(0, len(codes), width)]
                # Arabic letters come in the form that they have in the word; this makes them letters again.
                shown = [(glyph, unicodedata.normalize("NFKC", texts.get(glyph, ""))) for glyph in glyphs]
                shown = [(glyph, text) for glyph, text in shown if not text.isspace()]
                if shown:
                    runs.append((x, name, [glyph for glyph, _ in shown], [text for _, text in shown]))
        return sorted(runs, key=lambda run: run[0])

    def font(self, number):
        """Its name, the bytes of a glyph's number, and the text of each glyph."""
        if number not in self.cache:
            head = self.objects[number][0]
            composite = b"/Type0" in head
            described = re.search(rb"/FontDescriptor (\d+)", head)
            name = re.search(rb"/BaseFont\s*/(\S+)", head) or re.search(rb"/FontName\s*/(\S+)", self.objects[int(described[1])][0])
            to_unicode = re.search(rb"/ToUnicode (\d+)", head)
            texts = unicode_map(self.objects[int(to_unicode[1])][1]) if to_unicode else {}
            self.cache[number] = re.sub(r"^[A-Z]{6}\+", "", name[1].decode()), 2 if composite else 1, texts
        return self.cache[number]


def unicode_map(source):
    def text(digits):
        return bytes.fromhex(digits.decode()).decode("utf-16-be")

    found = {}
    for block in re.findall(rb"beginbfchar(.*?)endbfchar", source, re.S):
        found.update((int(code, 16), text(value)) for code, value in re.findall(rb"<(\w+)>\s*<(\w+)>", block))
    for block in re.findall(rb"beginbfrange(.*?)endbfrange", source, re.S):
        for low, high, value in re.findall(rb"<(\w+)>\s*<(\w+)>\s*<(\w+)>", block):
            first = text(value)
            found.update((code, first[:-1] + chr(ord(first[-1]) + code - int(low, 16)))
                         for code in range(int(low, 16), int(high, 16) + 1))
    return found


def convert(server, html):
    request = urllib.request.Request(server.rstrip("/") + "/convert", json.dumps({"html": html}).encode(),
                                     {"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            return response.read()
    except urllib.error.HTTPError as error:
        sys.exit(f"::error::The server answered {error.code}: {error.read().decode(errors='replace')[:500]}")


def main():
    if len(sys.argv) != 2:
        sys.exit(f"usage: {sys.argv[0]} <URL of a server>")
    cases, failures = [], []

    def case(label, lang, html, fonts, check=None):
        cases.append((label, f'<section lang="{lang}">{html}</section>', fonts, check))

    def has_text(expected):
        # Half of it, because a glyph that joins letters, as in Hindi, need not say which.
        def check(runs):
            shown = {letter for _, _, _, texts in runs for letter in "".join(texts)}
            missing = set(unicodedata.normalize("NFKC", expected)) - shown - {" "}
            return len(missing) > len(set(expected)) / 2 and f"does not have the text {''.join(sorted(missing))!r}"
        return check

    for label, lang, name, font in NAMES:
        regular = font if font == "LiberationSans" else f"{font}-Regular"
        case(label, lang, name, {regular}, has_text(name))
        case(f"{label}, bold", lang, f"<b>{name}</b>", {f"{font}-Bold"}, has_text(name))
    for font, languages in LANGUAGES.items():
        for lang in languages:
            # Each in a document of its own, as Chrome decides, and below all in one, where the engine has to.
            runs = Pdf(convert(sys.argv[1], f'<!DOCTYPE html><html lang="{lang}"><meta charset="utf-8">直<b>直</b>')).pages()[0]
            if (fonts := {name for _, name, _, _ in runs}) != {f"{font}-Regular", f"{font}-Bold"}:
                failures.append(f"直 in {lang or 'no language'}: prints with {', '.join(sorted(fonts))}, not {font}")
            case(f"直 in {lang or 'no language'}, among others", lang, "直", {f"{font}-Regular"})
    # These printed before the image had fonts for other scripts, and the CJK fonts have them, too.
    for lang in ("en", "ja", "zh-Hans", "ko", "ar"):
        case(f"signs in {lang}", lang, "No. 1 → ☎", {"LiberationSans", "NotoColorEmoji"})

    def joins(runs):
        glyphs = [glyph for _, _, shown, _ in runs for glyph in shown]
        return len(set(glyphs)) != 3 and f"has the same form of a letter at the start, in the middle, and at the end: {glyphs}"
    case("Arabic letters that join", "ar", "ححح", {"NotoSansArabic-Regular"}, joins)

    def both_ways(runs):
        # A glyph that is two Arabic letters has the first of them on the right.
        line = "".join(text[::-1] for _, _, _, texts in runs for text in texts)
        expected = "Invoice1042for" + "ليلىحسن"[::-1] + "(3items)"
        return line != expected and f"shows, from left to right, {line!r}, not {expected!r}"
    case("Arabic in an English line", "en", "Invoice 1042 for ليلى حسن (3 items)",
         {"LiberationSans", "NotoSansArabic-Regular"}, both_ways)

    html = ('<!DOCTYPE html><meta charset="utf-8"><style>section{font:20px Arial;break-after:page}</style>'
            + "".join(html for _, html, _, _ in cases))
    pages = Pdf(convert(sys.argv[1], html)).pages()
    if len(pages) != len(cases):
        sys.exit(f"::error::The PDF has {len(pages)} pages, not {len(cases)}.")
    for (label, _, expected, check), runs in zip(cases, pages):
        boxes = sum(glyphs.count(0) for _, name, glyphs, _ in runs if name.startswith("Liberation"))
        fonts = {name for _, name, _, _ in runs}
        if boxes:
            failures.append(f"{label}: {boxes} characters print as empty boxes")
        elif fonts != expected:
            failures.append(f"{label}: prints with {', '.join(sorted(fonts)) or 'no font'}, not {', '.join(sorted(expected))}")
        elif check and (problem := check(runs)):
            failures.append(f"{label}: {problem}")
    for failure in failures:
        print(f"::error::{failure}", file=sys.stderr)
    if failures:
        sys.exit(1)
    print(f"Names in {len(NAMES)} languages print, regular and bold, each with the font for it")


if __name__ == "__main__":
    main()
