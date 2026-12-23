/**
 * Reads what the tests need from a PDF: pages and their boxes, text, fonts, fills, title, and tags.
 *
 * A real, if small, parser: it follows the cross-reference table and decompresses streams, so a test asserts what a
 * reader would show rather than what bytes happen to appear in the file.
 */

import { inflateSync } from "node:zlib";

/** An object by number. */
class Ref {
  constructor(readonly number: number) {}
}
/** A string's bytes, one to a character. */
class Text {
  constructor(readonly raw: string) {}
}
/** A word outside of any object: an operator in a page's content, or `obj` and the like. */
class Word {
  constructor(readonly name: string) {}
}
class PdfStream {
  constructor(
    readonly dictionary: Dictionary,
    readonly raw: Buffer,
  ) {}
}
type Dictionary = { [name: string]: Value };
/** A name is a string. */
type Value = undefined | null | boolean | number | string | Text | Ref | Word | PdfStream | Value[] | Dictionary;
type Matrix = readonly [number, number, number, number, number, number];

const SPACE = "[\\0\\t\\n\\f\\r ]",
  REGULAR = "[^\\0\\t\\n\\f\\r ()<>\\[\\]{}/%]";
const TOKEN = new RegExp(
  `(?:${SPACE}|%[^\\r\\n]*)*(?:(?<ref>\\d+)${SPACE}+\\d+${SPACE}+R(?!${REGULAR})|(?<number>[+-]?(?:\\d+\\.?\\d*|\\.\\d+))(?!${REGULAR})` +
    `|/(?<name>${REGULAR}*)|<(?<hex>[\\da-fA-F\\s]*)>|(?<mark><<|>>|[\\[\\](){}])|(?<word>${REGULAR}+))`,
  "y",
);
const PIECE = /[^()\\]+|\\(?:([0-7]{1,3})|\r?\n|([^]))|[()]/y;
const ESCAPES: Record<string, string> = { n: "\n", r: "\r", t: "\t", b: "\b", f: "\f" };
const IDENTITY: Matrix = [1, 0, 0, 1, 0, 0];

const dictionary = (value: Value) => value as Dictionary;
const numbers = (values: Value[]) => values as number[];

class Lexer {
  constructor(
    readonly data: string,
    public position = 0,
  ) {}

  /** The next object or word, or undefined at the end. */
  next(): Value {
    TOKEN.lastIndex = this.position;
    const groups = TOKEN.exec(this.data)?.groups;
    if (!groups) return undefined;
    this.position = TOKEN.lastIndex;
    const { ref, number, name, hex, mark, word } = groups;
    if (ref !== undefined) return new Ref(Number(ref));
    if (number !== undefined) return Number(number);
    if (name !== undefined) return name.replace(/#([\da-f]{2})/gi, (_, code) => String.fromCharCode(parseInt(code, 16)));
    if (hex !== undefined)
      return new Text(Buffer.from(hex.replace(/\s/g, "").replace(/^(..)*.$/, "$&0"), "hex").toString("latin1"));
    if (mark === "(") return this.#string();
    if (mark === "[") return [...this.#until("]")];
    if (mark === "<<") {
      const items = [...this.#until(">>")];
      return Object.fromEntries(items.flatMap((key, at) => (at % 2 ? [] : [[key as string, items[at + 1]]])));
    }
    const literals: Record<string, Value> = { true: true, false: false, null: null };
    return word !== undefined && word in literals ? literals[word] : new Word(word ?? mark!);
  }

  *#until(end: string) {
    for (;;) {
      const value = this.next();
      if (value === undefined) throw new Error(`the PDF ends before ${end}`);
      if (value instanceof Word && value.name === end) return;
      yield value;
    }
  }

  #string() {
    let text = "";
    for (let depth = 1; ;) {
      PIECE.lastIndex = this.position;
      const match = PIECE.exec(this.data);
      if (!match) throw new Error("a string in the PDF does not end");
      this.position = PIECE.lastIndex;
      const [piece, octal, escaped] = match;
      if (piece === ")" && --depth === 0) return new Text(text);
      if (piece === "(") depth++;
      if (octal) text += String.fromCharCode(parseInt(octal, 8) & 255);
      else if (escaped) text += ESCAPES[escaped] ?? escaped;
      else if (piece[0] !== "\\") text += piece;
    }
  }
}

export class Pdf {
  readonly #text: string;
  readonly #offsets = new Map<number, number>();
  readonly #trailer: Dictionary;
  readonly #catalog: Dictionary;

  constructor(readonly data: Buffer) {
    this.#text = data.toString("latin1");
    if (!this.#text.startsWith("%PDF-")) throw new Error(`not a PDF: ${JSON.stringify(this.#text.slice(0, 80))}`);
    const tail = this.#text.slice(-80);
    if (!/%%EOF[\r\n ]*$/.test(tail)) throw new Error(`the PDF does not end with %%EOF: ${JSON.stringify(tail)}`);
    const lexer = new Lexer(this.#text, Number(/startxref\s+(\d+)\s+%%EOF[\r\n ]*$/.exec(tail)?.[1]));
    const word = () => (lexer.next() as Word | undefined)?.name;
    if (word() !== "xref") throw new Error("the PDF has no cross-reference table where startxref points");
    for (let first; typeof (first = lexer.next()) === "number";) {
      const count = lexer.next() as number;
      for (let number = first; number < first + count; number++) {
        const offset = lexer.next() as number;
        lexer.next();
        if (word() === "n") this.#offsets.set(number, offset);
      }
    }
    this.#trailer = dictionary(lexer.next());
    this.#catalog = dictionary(this.get(this.#trailer.Root));
  }

  /** The value, or the object that it refers to. */
  get(value: Value): Value {
    while (value instanceof Ref) {
      const lexer = new Lexer(this.#text, this.#offsets.get(value.number));
      for (let word = 0; word < 3; word++) lexer.next(); // "<number> <generation> obj"
      value = lexer.next();
      const stream = /\s*stream\r?\n/y;
      stream.lastIndex = lexer.position;
      if (value && typeof value === "object" && stream.test(this.#text)) {
        const length = this.get(dictionary(value).Length) as number;
        return new PdfStream(dictionary(value), this.data.subarray(stream.lastIndex, stream.lastIndex + length));
      }
    }
    return value;
  }

  content(value: Value) {
    const stream = this.get(value) as PdfStream;
    let data: Uint8Array = stream.raw;
    for (const name of [this.get(stream.dictionary.Filter) ?? []].flat()) {
      if (name !== "FlateDecode") throw new Error(`no decoder for ${name}`);
      data = inflateSync(data);
    }
    return Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString("latin1");
  }

  get pages(): Page[] {
    const walk = (value: Value, inherited: Dictionary): Page[] => {
      const node = { ...inherited, ...dictionary(this.get(value)) };
      if (node.Type !== "Pages") return [new Page(this, node)];
      const { MediaBox, Resources } = node;
      return (this.get(node.Kids) as Value[]).flatMap((kid) => walk(kid, { MediaBox, Resources }));
    };
    return walk(this.#catalog.Pages, {});
  }

  get page() {
    return this.pages[0]!;
  }

  get title() {
    const title = this.get(dictionary(this.get(this.#trailer.Info))?.Title) as Text | undefined;
    if (!title) return null;
    const bytes = Buffer.from(title.raw, "latin1");
    if (title.raw.startsWith("\xfe\xff")) return bytes.subarray(2).swap16().toString("utf16le");
    return title.raw.startsWith("\xef\xbb\xbf") ? bytes.toString("utf8", 3) : title.raw;
  }

  get tagged() {
    return "StructTreeRoot" in this.#catalog;
  }

  /** The structure elements' types, in document order. */
  get roles() {
    const walk = (value: Value): string[] => {
      const node = this.get(value);
      if (Array.isArray(node)) return node.flatMap(walk);
      if (!node || typeof node !== "object") return [];
      const { S, K } = dictionary(node);
      return [...(S ? [S as string] : []), ...walk(K)];
    };
    return walk(this.#catalog.StructTreeRoot);
  }

  get text() {
    return this.pages.map((page) => page.text).join("\n");
  }
}

export type Span = { text: string; x: number; y: number };
export type Box = { x: number; y: number; width: number; height: number };
/** The color as its three components, such as "1 0 0". */
export type Fill = Box & { color: string };
type Operation = { name: string; operands: Value[]; matrix: Matrix; resources: Dictionary };

export class Page {
  constructor(
    readonly pdf: Pdf,
    readonly node: Dictionary,
  ) {}

  /** Width and height in points. */
  get size(): [number, number] {
    const [left, bottom, right, top] = (this.pdf.get(this.node.MediaBox) as Value[]).map((side) => this.pdf.get(side) as number);
    return [round(right! - left!, 2), round(top! - bottom!, 2)];
  }

  /** What draws the page, forms included. */
  operations() {
    const data = [this.pdf.get(this.node.Contents)]
      .flat()
      .map((part) => this.pdf.content(part))
      .join("\n");
    return this.#run(data, dictionary(this.pdf.get(this.node.Resources)) ?? {}, IDENTITY);
  }

  *#run(data: string, resources: Dictionary, matrix: Matrix): Generator<Operation> {
    const lexer = new Lexer(data),
      stack: Matrix[] = [];
    let operands: Value[] = [];
    for (let token; (token = lexer.next()) !== undefined;) {
      if (!(token instanceof Word)) {
        operands.push(token);
        continue;
      }
      const { name } = token;
      if (name === "q") stack.push(matrix);
      else if (name === "Q") matrix = stack.pop() ?? matrix;
      else if (name === "cm") matrix = multiply(operands as unknown as Matrix, matrix);
      else if (name === "Do") {
        const form = this.#resource(resources, "XObject", operands[0]) as PdfStream;
        if (form.dictionary.Subtype === "Form") {
          const own = (this.pdf.get(form.dictionary.Matrix) as unknown as Matrix) ?? IDENTITY;
          const inner = dictionary(this.pdf.get(form.dictionary.Resources)) ?? resources;
          yield* this.#run(this.pdf.content(form), inner, multiply(own, matrix));
        }
      }
      yield { name, operands, matrix, resources };
      operands = [];
    }
  }

  #resource(resources: Dictionary, kind: string, name: Value) {
    return this.pdf.get(dictionary(this.pdf.get(resources[kind]))[name as string]);
  }

  /** Each shown string and where it starts, in points from the page's bottom left. */
  get spans() {
    const found: Span[] = [],
      fonts = new Map<Value, Decoder>();
    let decode: Decoder = (raw) => raw,
      text = IDENTITY,
      line = IDENTITY;
    for (const { name, operands, matrix, resources } of this.operations()) {
      if (name === "BT") text = line = IDENTITY;
      else if (name === "Tf") {
        const key = dictionary(this.pdf.get(resources.Font))[operands[0] as string];
        const id = key instanceof Ref ? key.number : key;
        if (!fonts.has(id)) fonts.set(id, this.#decoder(dictionary(this.pdf.get(key))));
        decode = fonts.get(id)!;
      } else if (name === "Tm") text = line = operands as unknown as Matrix;
      else if (name === "Td" || name === "TD") {
        const [x, y] = numbers(operands);
        text = line = multiply([1, 0, 0, 1, x!, y!], line);
      } else if (name === "Tj" || name === "TJ") {
        const shown = operands
          .flat()
          .filter((item) => item instanceof Text)
          .map((item) => decode(item.raw))
          .join("");
        const [, , , , x, y] = multiply(text, matrix);
        found.push({ text: shown, x, y });
      }
    }
    return found;
  }

  /** The shown text without white space, which Chromium positions rather than writes. */
  get text() {
    return this.spans
      .map(({ text }) => text)
      .join("")
      .replace(/\s/g, "");
  }

  /** Each filled rectangle, in points. */
  get fills() {
    const found: Fill[] = [],
      stack: string[] = [];
    let color = "0 0 0",
      boxes: Box[] = [];
    for (const { name, operands, matrix } of this.operations()) {
      if (name === "q") stack.push(color);
      else if (name === "Q") color = stack.pop() ?? color;
      else if (name === "rg")
        color = numbers(operands)
          .map((value) => round(value, 2))
          .join(" ");
      else if (name === "g")
        color = Array(3)
          .fill(round(operands[0] as number, 2))
          .join(" ");
      else if (name === "re") {
        const [x, y, width, height] = operands as [number, number, number, number];
        const [x0, y0] = apply(matrix, x, y),
          [x1, y1] = apply(matrix, x + width, y + height);
        boxes.push({
          x: round(Math.min(x0, x1), 1),
          y: round(Math.min(y0, y1), 1),
          width: round(Math.abs(x1 - x0), 1),
          height: round(Math.abs(y1 - y0), 1),
        });
      } else if (/^[fF]\*?$/.test(name)) {
        found.push(...boxes.map((box) => ({ color, ...box })));
        boxes = [];
      } else if (/^[nSsB]$/.test(name)) boxes = [];
    }
    return found;
  }

  get colors() {
    return new Set(this.fills.map(({ color }) => color));
  }

  /** The pixels of each bitmap that is drawn, a character for each byte. */
  get bitmaps() {
    return [...this.operations()].filter(({ name }) => name === "Do")
      .map(({ operands, resources }) => this.#resource(resources, "XObject", operands[0]) as PdfStream)
      .filter(({ dictionary }) => dictionary.Subtype === "Image")
      .map((bitmap) => this.pdf.content(bitmap));
  }

  /** How many times a bitmap is drawn. */
  get images() {
    return this.bitmaps.length;
  }

  /** The names of the fonts that text is shown in, without the prefix of a subset. */
  get fonts() {
    const used = [...this.operations()]
      .filter(({ name }) => name === "Tf")
      .map(({ operands, resources }) => dictionary(this.#resource(resources, "Font", operands[0])).BaseFont as string);
    return new Set(used.map((name) => name.replace(/^[A-Z]{6}\+/, "")));
  }

  #decoder(font: Dictionary): Decoder {
    if (!font.ToUnicode) return (raw) => raw;
    const map = this.pdf.content(font.ToUnicode),
      table = new Map<number, string>();
    const text = (hex: string) => Buffer.from(hex, "hex").swap16().toString("utf16le");
    for (const [, block] of map.matchAll(/beginbfchar([^]*?)endbfchar/g))
      for (const [, code, value] of block!.matchAll(/<(\w+)>\s*<(\w+)>/g)) table.set(parseInt(code!, 16), text(value!));
    for (const [, block] of map.matchAll(/beginbfrange([^]*?)endbfrange/g))
      for (const [, low, high, value] of block!.matchAll(/<(\w+)>\s*<(\w+)>\s*<(\w+)>/g)) {
        const first = text(value!),
          start = parseInt(low!, 16);
        for (let step = 0; step <= parseInt(high!, 16) - start; step++)
          table.set(start + step, first.slice(0, -1) + String.fromCharCode(first.charCodeAt(first.length - 1) + step));
      }
    const code = font.Subtype === "Type0" ? /([^])([^])/g : /()([^])/g;
    return (raw) =>
      raw.replace(code, (_, high, low) => table.get(((high && high.charCodeAt(0)) << 8) + low.charCodeAt(0)) ?? "\ufffd");
  }
}

type Decoder = (raw: string) => string;

function round(value: number, digits: number) {
  return Number(value.toFixed(digits)) + 0;
}

function multiply([a, b, c, d, e, f]: Matrix, [g, h, i, j, k, m]: Matrix): Matrix {
  return [a * g + b * i, a * h + b * j, c * g + d * i, c * h + d * j, e * g + f * i + k, e * h + f * j + m];
}

function apply([a, b, c, d, e, f]: Matrix, x: number, y: number): [number, number] {
  return [a * x + c * y + e, b * x + d * y + f];
}
