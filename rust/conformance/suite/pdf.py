"""Reads what the tests need from a PDF: pages and their boxes, text, fonts, fills, title, and tags.

A real, if small, parser: it follows the cross-reference table and decompresses streams, so a test
asserts what a reader would show rather than what bytes happen to appear in the file.
"""

import re
import zlib


class Name(str):
    __slots__ = ()


class Ref(tuple):
    __slots__ = ()


class Operator(str):
    __slots__ = ()


_SPACE = b"\x00\t\n\x0c\r "
_DELIMITERS = b"()<>[]{}/%"
_REGULAR = re.compile(rb"[^\x00\t\n\x0c\r ()<>\[\]{}/%]+")
_NUMBER = re.compile(rb"[+-]?(?:\d+\.?\d*|\.\d+)\Z")
_REFERENCE = re.compile(rb"(\d+)[\x00\t\n\x0c\r ]+(\d+)[\x00\t\n\x0c\r ]+R(?![^\x00\t\n\x0c\r ()<>\[\]{}/%])")
_ESCAPES = {b"n": b"\n", b"r": b"\r", b"t": b"\t", b"b": b"\b", b"f": b"\f"}


class Lexer:
    def __init__(self, data, position=0):
        self.data = data
        self.position = position

    def skip_space(self):
        data = self.data
        while self.position < len(data):
            byte = data[self.position]
            if byte in _SPACE:
                self.position += 1
            elif byte == 0x25:
                while self.position < len(data) and data[self.position] not in b"\r\n":
                    self.position += 1
            else:
                return True
        return False

    def next(self, references=True):
        """The next object or operator; raises EOFError at the end."""
        if not self.skip_space():
            raise EOFError
        data, at = self.data, self.position
        byte = data[at:at + 1]
        if byte == b"/":
            match = _REGULAR.match(data, at + 1)
            raw = match.group() if match else b""
            self.position = at + 1 + len(raw)
            raw = re.sub(rb"#([0-9A-Fa-f]{2})", lambda m: bytes([int(m[1], 16)]), raw)
            return Name(raw.decode("latin-1"))
        if data.startswith(b"<<", at):
            self.position = at + 2
            result = {}
            while True:
                self.skip_space()
                if self.data.startswith(b">>", self.position):
                    self.position += 2
                    return result
                key = self.next()
                result[key] = self.next()
        if byte == b"<":
            end = data.index(b">", at)
            self.position = end + 1
            digits = re.sub(rb"\s", b"", data[at + 1:end])
            return bytes.fromhex((digits + b"0" * (len(digits) % 2)).decode())
        if byte == b"(":
            return self._literal()
        if byte == b"[":
            self.position = at + 1
            result = []
            while True:
                self.skip_space()
                if self.data[self.position:self.position + 1] == b"]":
                    self.position += 1
                    return result
                result.append(self.next())
        if references and (match := _REFERENCE.match(data, at)):
            self.position = match.end()
            return Ref((int(match[1]), int(match[2])))
        match = _REGULAR.match(data, at)
        if not match:
            self.position = at + 1
            return Operator(byte.decode("latin-1"))
        token = match.group()
        self.position = match.end()
        if _NUMBER.match(token):
            return float(token) if b"." in token else int(token)
        constants = {b"true": True, b"false": False, b"null": None}
        return constants[token] if token in constants else Operator(token.decode("latin-1"))

    def _literal(self):
        data, out, depth = self.data, bytearray(), 1
        at = self.position + 1
        while True:
            byte = data[at:at + 1]
            if byte == b"\\":
                following = data[at + 1:at + 2]
                if octal := re.compile(rb"[0-7]{1,3}").match(data, at + 1):
                    out.append(int(octal.group(), 8) & 255)
                    at = octal.end()
                    continue
                out += _ESCAPES.get(following, b"" if following in b"\r\n" else following)
                at += 2
                continue
            if byte == b"(":
                depth += 1
            elif byte == b")":
                depth -= 1
                if depth == 0:
                    self.position = at + 1
                    return bytes(out)
            elif not byte:
                raise ValueError("unterminated string")
            out += byte
            at += 1


class Stream:
    def __init__(self, dictionary, raw):
        self.dictionary = dictionary
        self.raw = raw


class Pdf:
    def __init__(self, data):
        self.data = data
        if not data.startswith(b"%PDF-"):
            raise AssertionError(f"not a PDF: {data[:80]!r}")
        if not data.rstrip(b"\r\n ").endswith(b"%%EOF"):
            raise AssertionError(f"the PDF does not end with %%EOF: {data[-80:]!r}")
        start = int(re.findall(rb"startxref\s+(\d+)", data)[-1])
        self.offsets = {}
        lexer = Lexer(data, start)
        if lexer.next() != "xref":
            raise AssertionError("the PDF has no cross-reference table where startxref points")
        while isinstance(first := lexer.next(references=False), int):
            count = lexer.next(references=False)
            for number in range(first, first + count):
                offset = lexer.next(references=False)
                lexer.next(references=False)
                if lexer.next() == "n":
                    self.offsets[number] = offset
        self.trailer = lexer.next()
        self.catalog = self.get(self.trailer["Root"])

    def get(self, value):
        while isinstance(value, Ref):
            lexer = Lexer(self.data, self.offsets[value[0]])
            for _ in range(3):  # "<number> <generation> obj"
                lexer.next(references=False)
            value = lexer.next()
            if isinstance(value, dict):
                lexer.skip_space()
                if self.data.startswith(b"stream", lexer.position):
                    begin = lexer.position + 6
                    begin += 2 if self.data[begin:begin + 2] == b"\r\n" else 1
                    length = self.get(value["Length"])
                    return Stream(value, self.data[begin:begin + length])
        return value

    def content(self, stream):
        stream = self.get(stream)
        data = stream.raw
        filters = self.get(stream.dictionary.get("Filter")) or []
        for name in filters if isinstance(filters, list) else [filters]:
            if name != "FlateDecode":
                raise AssertionError(f"no decoder for {name}")
            data = zlib.decompress(data)
        return data

    @property
    def pages(self):
        found = []

        def walk(node, inherited):
            node = self.get(node)
            merged = {**inherited, **{k: node[k] for k in ("MediaBox", "Resources") if k in node}}
            if node.get("Type") == "Pages":
                for kid in self.get(node["Kids"]):
                    walk(kid, merged)
            else:
                found.append(Page(self, {**node, **merged}))

        walk(self.catalog["Pages"], {})
        return found

    @property
    def title(self):
        info = self.get(self.trailer.get("Info")) or {}
        value = self.get(info.get("Title"))
        return None if value is None else text_string(value)

    @property
    def tagged(self):
        return "StructTreeRoot" in self.catalog

    @property
    def roles(self):
        """The structure elements' types, in document order."""
        found = []

        def walk(node):
            node = self.get(node)
            if isinstance(node, list):
                for kid in node:
                    walk(kid)
            elif isinstance(node, dict):
                if "S" in node:
                    found.append(str(node["S"]))
                if "K" in node:
                    walk(node["K"])

        if self.tagged:
            walk(self.catalog["StructTreeRoot"])
        return found

    @property
    def text(self):
        return "\n".join(page.text for page in self.pages)


class Page:
    def __init__(self, pdf, node):
        self.pdf = pdf
        self.node = node

    @property
    def size(self):
        """Width and height in points."""
        left, bottom, right, top = (self.pdf.get(v) for v in self.pdf.get(self.node["MediaBox"]))
        return round(right - left, 2), round(top - bottom, 2)

    def operations(self):
        """(operator, operands, transformation matrix), forms included."""
        contents = self.pdf.get(self.node.get("Contents"))
        parts = contents if isinstance(contents, list) else [self.node["Contents"]]
        data = b"\n".join(self.pdf.content(part) for part in parts)
        yield from self._run(data, self.pdf.get(self.node.get("Resources")) or {}, (1, 0, 0, 1, 0, 0))

    def _run(self, data, resources, matrix):
        lexer, operands, stack = Lexer(data), [], []
        while True:
            try:
                token = lexer.next(references=False)
            except EOFError:
                return
            if not isinstance(token, Operator):
                operands.append(token)
                continue
            if token == "q":
                stack.append(matrix)
            elif token == "Q" and stack:
                matrix = stack.pop()
            elif token == "cm":
                matrix = multiply(operands, matrix)
            elif token == "Do":
                form = self.pdf.get(self.pdf.get(resources["XObject"])[operands[0]])
                if form.dictionary.get("Subtype") == "Form":
                    inner = self.pdf.get(form.dictionary.get("Resources")) or resources
                    own = multiply(self.pdf.get(form.dictionary.get("Matrix")) or (1, 0, 0, 1, 0, 0), matrix)
                    yield from self._run(self.pdf.content(form), inner, own)
            yield token, operands, matrix, resources
            operands = []

    @property
    def spans(self):
        """(text, x, y) of each shown string, in points from the page's bottom left."""
        found, font, maps = [], None, {}
        text_matrix = line_matrix = (1, 0, 0, 1, 0, 0)
        for operator, operands, matrix, resources in self.operations():
            if operator == "BT":
                text_matrix = line_matrix = (1, 0, 0, 1, 0, 0)
            elif operator == "Tf":
                reference = self.pdf.get(resources["Font"])[operands[0]]
                if reference not in maps:
                    maps[reference] = self._to_unicode(self.pdf.get(reference))
                font = maps[reference]
            elif operator == "Tm":
                text_matrix = line_matrix = tuple(operands)
            elif operator in ("Td", "TD"):
                text_matrix = line_matrix = multiply((1, 0, 0, 1, *operands), line_matrix)
            elif operator in ("Tj", "TJ"):
                items = operands[0] if operator == "TJ" else operands
                text = "".join(decode(item, font) for item in items if isinstance(item, bytes))
                whole = multiply(text_matrix, matrix)
                found.append((text, whole[4], whole[5]))
        return found

    @property
    def text(self):
        """The shown text without white space, which Chromium positions rather than writes."""
        return re.sub(r"\s", "", "".join(text for text, _, _ in self.spans))

    @property
    def fills(self):
        """(color, (x, y, width, height)) of each filled rectangle, in points."""
        found, color, stack, boxes = [], (0, 0, 0), [], []
        for operator, operands, matrix, _ in self.operations():
            if operator == "q":
                stack.append(color)
            elif operator == "Q" and stack:
                color = stack.pop()
            elif operator == "rg":
                color = tuple(round(value, 2) for value in operands)
            elif operator == "g":
                color = (round(operands[0], 2),) * 3
            elif operator == "re":
                x, y, width, height = operands
                x0, y0 = apply(matrix, x, y)
                x1, y1 = apply(matrix, x + width, y + height)
                boxes.append((min(x0, x1), min(y0, y1), abs(x1 - x0), abs(y1 - y0)))
            elif operator in ("f", "F", "f*"):
                found += [(color, tuple(round(v, 1) for v in box)) for box in boxes]
                boxes = []
            elif operator in ("n", "S", "s", "B"):
                boxes = []
        return found

    @property
    def images(self):
        """How many times a bitmap is drawn."""
        def bitmap(name, resources):
            return self.pdf.get(self.pdf.get(resources["XObject"])[name]).dictionary.get("Subtype") == "Image"

        return sum(op == "Do" and bitmap(operands[0], resources) for op, operands, _, resources in self.operations())

    @property
    def fonts(self):
        """The names of the fonts that text is shown in, without the prefix of a subset."""
        used = {
            self.pdf.get(self.pdf.get(resources["Font"])[operands[0]])["BaseFont"]
            for operator, operands, _, resources in self.operations() if operator == "Tf"
        }
        return {re.sub(r"\A[A-Z]{6}\+", "", name) for name in used}

    def _to_unicode(self, font):
        if "ToUnicode" not in font:
            return None
        cmap = self.pdf.content(font["ToUnicode"])
        table = {}
        for block in re.findall(rb"beginbfchar(.*?)endbfchar", cmap, re.S):
            for code, value in re.findall(rb"<(\w+)>\s*<(\w+)>", block):
                table[int(code, 16)] = bytes.fromhex(value.decode()).decode("utf-16-be")
        for block in re.findall(rb"beginbfrange(.*?)endbfrange", cmap, re.S):
            for low, high, value in re.findall(rb"<(\w+)>\s*<(\w+)>\s*<(\w+)>", block):
                first = bytes.fromhex(value.decode()).decode("utf-16-be")
                for step in range(int(high, 16) - int(low, 16) + 1):
                    table[int(low, 16) + step] = first[:-1] + chr(ord(first[-1]) + step)
        return font.get("Subtype") == "Type0", table


def decode(raw, font):
    if font is None:
        return raw.decode("latin-1")
    wide, table = font
    step = 2 if wide else 1
    codes = (int.from_bytes(raw[i:i + step], "big") for i in range(0, len(raw), step))
    return "".join(table.get(code, "\ufffd") for code in codes)


def text_string(raw):
    if raw.startswith(b"\xfe\xff"):
        return raw[2:].decode("utf-16-be")
    if raw.startswith(b"\xef\xbb\xbf"):
        return raw[3:].decode("utf-8")
    return raw.decode("latin-1")


def multiply(first, second):
    a, b, c, d, e, f = first
    g, h, i, j, k, m = second
    return (a * g + b * i, a * h + b * j, c * g + d * i, c * h + d * j, e * g + f * i + k, e * h + f * j + m)


def apply(matrix, x, y):
    a, b, c, d, e, f = matrix
    return a * x + c * y + e, b * x + d * y + f
