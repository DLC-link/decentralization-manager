"""Check that a commit range only moves code.

The result is supporting evidence that a commit moves code without changing it.
It is not proof that behaviour is unchanged. The reviewer still reads the diff.

The script matches every line that the range adds with a line that it removes.
It removes whitespace outside string and char literals before it compares two
lines, and it keeps every literal byte for byte. It also drops comments. It
ignores lines that a move has to change: `use`, `mod` and `import` statements
(all their lines), a visibility prefix such as `pub(crate)` that whitespace
follows, blank lines, and comment lines.

The script also checks the order of the lines. Matched lines form blocks: runs
of lines that follow each other on both sides. Lines inside a function, struct,
enum or object must keep their order, and they must move with the item that
holds them. Whole items, such as functions, impl blocks or classes, may change
places. The script prints those changes as notes.

Usage: python3 move-check.py <base-ref> [<head-ref>] [--allow N]

Run it inside the repository. It exits 1 when more than N lines (default 0) are
added without a twin, removed without a twin, or out of order, and it prints
them.
"""
import argparse
import collections
import re
import subprocess
import sys

# A visibility prefix is "pub" or "pub(...)" followed by whitespace, so that a
# name such as `public_address` keeps its first letters.
VISIBILITY = re.compile(r"^pub(\([^)]*\))?\s+")
IGNORED = re.compile(r"^((pub(\([^)]*\))?\s+)?(use|mod)\s|#\[cfg\(test\)\]$|import\s|export\s*\{)")
IMPORT_START = re.compile(r"^((pub(\([^)]*\))?\s+)?use\s|import\s|export\s*\{)")
BARE = {"}", "{", ");", "},"}
# A brace opens a container when the statement before it starts with one of
# these words. Items inside a container may change order without a change in
# behaviour. Struct, enum and object bodies are not containers, because their
# field order can matter.
CONTAINER = re.compile(
    r"^(#\[[^\]]*\]\s*)*((pub(\([^)]*\))?|export|default|declare|abstract|unsafe)\s+)*"
    r"(impl|mod|trait|extern|class|interface|namespace|module)\b")
TS_EXT = (".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs")


class Lexer:
    """Split code from literals and comments, one line at a time.

    The state carries across lines, so a multi-line string, raw string, template
    literal or block comment is read correctly. It also tracks the braces, to
    tell whether a line sits inside a function body or at item level.
    """

    def __init__(self, ts):
        self.ts = ts
        self.literal = None  # (closing text, escapes allowed) of the open literal
        self.block_comment = False
        self.frames = []  # one bool per open brace: True for a container
        self.stmt = []  # code since the last ';', '{' or '}'

    def item_level(self):
        return all(self.frames)

    def line(self, text):
        """Return (code, key) for one line, and update the state.

        `code` keeps the original spacing without comments, for the ignore
        rules. `key` removes whitespace outside literals, for matching.
        """
        code, key = [], []
        i, n = 0, len(text)
        # A quoted literal that cannot span lines, and the state before it.
        # When it does not close on its line, the quote was plain text, such
        # as an apostrophe in JSX, and the line is read again after it.
        retry, plain_quote = None, -1
        while True:
            while i < n:
                if self.block_comment:
                    end = text.find("*/", i)
                    if end < 0:
                        i = n
                        break
                    self.block_comment = False
                    i = end + 2
                    continue
                if self.literal is not None:
                    end = self._literal_end(text, i)
                    piece = text[i:end]
                    code.append(piece)
                    key.append(piece)
                    i = end
                    continue
                c = text[i]
                if text.startswith("//", i):
                    break
                if text.startswith("/*", i):
                    self.block_comment = True
                    i += 2
                    continue
                opener = self._literal_start(text, i) if i != plain_quote else None
                if opener:
                    prefix_len, closer, escapes = opener
                    if self._single_line(closer):
                        retry = (i, len(code), len(key), list(self.stmt))
                    piece = text[i:i + prefix_len]
                    code.append(piece)
                    key.append(piece)
                    self.stmt.append('""')
                    self.literal = (closer, escapes)
                    i += prefix_len
                    continue
                self._code_char(c)
                code.append(c)
                if not c.isspace():
                    key.append(c)
                i += 1
            if retry and self.literal and self._single_line(self.literal[0]) and plain_quote < retry[0]:
                plain_quote, ncode, nkey, self.stmt = retry
                del code[ncode:], key[nkey:]
                self.literal, i = None, plain_quote
                continue
            break
        self.stmt.append(" ")
        return "".join(code), "".join(key)

    def _single_line(self, closer):
        """A char literal, or a quoted TypeScript string, ends with its line."""
        return closer == "'" or self.ts and closer == '"'

    def _code_char(self, c):
        """Track braces and statement text for one character of code."""
        if c == "{":
            head = "".join(self.stmt).strip()
            self.frames.append(bool(CONTAINER.match(head)))
            self.stmt = []
        elif c == "}":
            if self.frames:
                self.frames.pop()
            self.stmt = []
        elif c == ";":
            self.stmt = []
        else:
            self.stmt.append(c)

    def _literal_start(self, text, i):
        """Return (prefix length, closing text, escapes) when a literal starts at i."""
        c = text[i]
        prev = text[i - 1] if i else " "
        if self.ts:
            return (1, c, True) if c in "\"'`" else None
        if c == '"':
            return 1, '"', True
        if c in "rbc" and not (prev.isalnum() or prev == "_"):
            m = re.match(r'(br|cr|r|b|c)(#*)"', text[i:])
            if m and "r" in m.group(1):
                return m.end(), '"' + m.group(2), False
            if m and not m.group(2):
                return m.end(), '"', True
            if text.startswith("b'", i):
                return 2, "'", True
        if c == "'":
            # A char literal is an escape or one character, then a quote.
            # Anything else is a lifetime or a loop label.
            if text.startswith("\\", i + 1) or text[i + 2:i + 3] == "'":
                return 1, "'", True
        return None

    def _literal_end(self, text, i):
        """Find where the open literal closes, and close it if it does."""
        closer, escapes = self.literal
        j = i
        while j < len(text):
            if escapes and text[j] == "\\":
                j += 2
                continue
            if text.startswith(closer, j):
                self.literal = None
                return j + len(closer)
            j += 1
        return len(text)


Line = collections.namedtuple("Line", "section path no key text run item anchor")


def parse(diff):
    """Read a full-context diff into kept removed and added lines."""
    removed, added = [], []
    section, run, path_old, path_new = -1, 0, None, None
    lex = {}
    in_block = {"+": False, "-": False}
    anchor = 0
    no = {"-": 0, "+": 0}
    last_side = None
    for line in diff.splitlines():
        if line.startswith("diff --git "):
            section += 1
            path_old = path_new = None
            in_block = {"+": False, "-": False}
            anchor, last_side = 0, None
            continue
        if line.startswith("--- "):
            path_old = line[6:] if line.startswith("--- a/") else None
            continue
        if line.startswith("+++ "):
            path_new = line[6:] if line.startswith("+++ b/") else None
            ts = (path_new or path_old or "").endswith(TS_EXT)
            lex = {"-": Lexer(ts), "+": Lexer(ts)}
            continue
        if line.startswith("@@"):
            m = re.match(r"@@ -(\d+)(?:,\d+)? \+(\d+)", line)
            no = {"-": int(m.group(1)) - 1, "+": int(m.group(2)) - 1} if m else no
            in_block = {"+": False, "-": False}
            continue
        side = line[:1]
        if side not in (" ", "+", "-") or not lex:
            continue
        body = line[1:]
        sides = ("-", "+") if side == " " else (side,)
        results = {}
        for s in sides:
            no[s] += 1
            starts_in_literal = lex[s].literal is not None
            item = lex[s].item_level()
            code, key = lex[s].line(body)
            results[s] = (starts_in_literal, item, code, key)
        if side == " ":
            anchor += 1
            last_side = None
            for s in sides:
                stripped = results[s][2].strip()
                if in_block[s]:
                    in_block[s] = not closes_block(stripped)
                elif IMPORT_START.match(stripped) and opens_block(stripped):
                    in_block[s] = True
            continue
        if side != last_side:
            run += 1
            last_side = side
        starts_in_literal, item, code, key = results[side]
        stripped = code.strip()
        if not starts_in_literal:
            if in_block[side]:
                in_block[side] = not closes_block(stripped)
                continue
            if IMPORT_START.match(stripped) and opens_block(stripped):
                in_block[side] = True
                continue
            if not stripped or IGNORED.match(stripped):
                continue
            m = VISIBILITY.match(stripped)
            if m:
                key = key[len("".join(m.group(0).split())):]
            if key in BARE:
                continue
        path = path_new if side == "+" else path_old
        target = added if side == "+" else removed
        target.append(Line(section, path, no[side], key, body.strip(), run, item, anchor))
    return removed, added


def opens_block(stripped):
    """Tell whether a use or import statement continues on the next line."""
    if stripped.startswith(("import", "export")):
        return not (" from " in stripped or stripped.endswith(";") or stripped[6:].lstrip()[:1] in "'\"")
    return not stripped.endswith(";")


def closes_block(stripped):
    return stripped.endswith(";") or " from " in stripped or stripped.startswith("} from")


Block = collections.namedtuple("Block", "a r size")


def match_blocks(removed, added):
    """Pair added lines with removed lines, in blocks that keep their order.

    A block grows while the next added line in the same run matches the next
    removed line in the same run. This is the rule that git's --color-moved
    uses to find moved blocks.
    """
    by_key = collections.defaultdict(list)
    for i, r in enumerate(removed):
        by_key[r.key].append(i)
    used = set()
    blocks = []

    def close(start, length, cands, prev):
        starts = [p - length + 1 for p in cands]
        best = min(starts, key=lambda s: (
            not (prev and removed[s].run == removed[prev.r].run and s == prev.r + prev.size),
            not (prev and removed[s].run == removed[prev.r].run and s > prev.r),
            s))
        used.update(range(best, best + length))
        blocks.append(Block(start, best, length))

    i = 0
    while i < len(added):
        cands = [p for p in by_key.get(added[i].key, []) if p not in used]
        if not cands:
            i += 1
            continue
        start, length = i, 1
        prev = next((b for b in reversed(blocks) if added[b.a].run == added[i].run), None)
        while i + 1 < len(added) and added[i + 1].run == added[i].run:
            nxt = [p + 1 for p in cands if p + 1 < len(removed) and p + 1 not in used
                   and removed[p + 1].run == removed[p].run and removed[p + 1].key == added[i + 1].key]
            if not nxt:
                break
            cands, length, i = nxt, length + 1, i + 1
        close(start, length, cands, prev)
        i += 1
    return blocks, used


def check_order(removed, added, blocks):
    """Return (reordered blocks, whole items that changed places)."""
    bad, notes = [], []
    last = {}  # (added run, removed run) -> the previous block
    for b in sorted(blocks, key=lambda b: b.a):
        a, r = added[b.a], removed[b.r]
        prev = last.get((a.run, r.run))
        last[(a.run, r.run)] = b
        whole_item = a.item and r.item
        follows = prev is not None and prev.r < b.r
        in_place = prev is None and a.section == r.section and a.anchor == r.anchor
        if whole_item:
            if prev is not None and not follows:
                notes.append(b)
            continue
        if follows or in_place:
            continue
        bad.append(b)
    return bad, notes


def where(line):
    return f"{line.path}:{line.no}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("base")
    ap.add_argument("head", nargs="?", default="HEAD")
    ap.add_argument("--allow", type=int, default=0)
    args = ap.parse_args()
    # Full-file context lets the script follow a use block across unchanged
    # lines, and lets it track the braces of every file. The histogram
    # algorithm keeps common lines such as "}" from splitting a moved block.
    diff = subprocess.run(
        ["git", "diff", "-U100000", "--histogram", "--no-color", "--no-ext-diff",
         "--src-prefix=a/", "--dst-prefix=b/", f"{args.base}..{args.head}"],
        check=True, capture_output=True, text=True).stdout

    removed, added = parse(diff)
    blocks, used = match_blocks(removed, added)
    matched_added = {b.a + k for b in blocks for k in range(b.size)}
    new_lines = [x for i, x in enumerate(added) if i not in matched_added]
    lost_lines = [x for i, x in enumerate(removed) if i not in used]
    bad, notes = check_order(removed, added, blocks)
    out_of_order = sum(b.size for b in bad)

    print(f"move-check: {len(matched_added)} lines moved, {len(new_lines)} added without a twin, "
          f"{len(lost_lines)} removed without a twin, {out_of_order} out of order")
    for label, lines in (("+", new_lines), ("-", lost_lines)):
        counts = collections.Counter(x.key for x in lines)
        first = {}
        for x in lines:
            first.setdefault(x.key, x)
        for key, n in list(counts.items())[:40]:
            print(f"  {label} ({n}) {where(first[key])}: {first[key].text}")
    for b in bad[:40]:
        a, r = added[b.a], removed[b.r]
        print(f"  ~ ({b.size}) {where(a)}: {a.text}  [from {where(r)}, order or position changed]")
    for b in notes[:40]:
        a, r = added[b.a], removed[b.r]
        print(f"  note: whole item changed place: {where(a)}: {a.text}  [from {where(r)}]")
    if max(len(new_lines), len(lost_lines), out_of_order) > args.allow:
        print("move-check: FAIL. Explain each line above in the PR, or move the logic change to its own PR.")
        sys.exit(1)
    print("move-check: PASS. This supports the claim that the range only moves code. "
          "It does not prove that behaviour is unchanged.")


if __name__ == "__main__":
    main()
