#!/usr/bin/env python3
"""Hold memslab's source to its unsafe-code policy, by reading it.

Run with `python3 ci/unsafe_check.py` from `.github/workflows/ci.yml`'s
`unsafe-check` job. `--crate memslab-uring --workflow
.github/workflows/uring.yml`, from that workflow, holds the other crate to it,
with an allowlist and fuzz targets of its own. `--selftest` holds the reader to
sources and trees written by hand, and builds nothing.

Ported from al8n/fulmar, `xtask/src/unsafe_check.rs` at `3410509`: the policy
of its module doc (lines 1-60) and its constants (lines 75-107). memslab
changed:

- One crate in each run. Its root is `src/lib.rs`, and no `cargo metadata` is
  read.
- The allowlist, `ci/unsafe_allowlist.txt`, names one module path per line,
  written `a::b` from the crate root, with no crate column.
- The fuzz rule reads the one cargo-fuzz workspace, `fuzz/`, and the job
  `fuzz` (fulmar's is `fuzz-smoke`). It reads the manifest with `tomllib`.
- There is no SIMD dependency list, and so no gate set to print.

# The policy

- The crate root carries `#![forbid(unsafe_code)]` or `#![deny(unsafe_code)]`,
  unconditionally or as `#![cfg_attr(not(test), ...)]`. No other `cfg_attr`
  condition counts: it would leave some build that is not a test build without
  the lint.
- `unsafe_code` is lowered only on an allowlisted module. An attribute that
  lowers it (`allow`, `expect` or `warn`, bare or inside a `cfg_attr`) sits on
  a `mod` item, or at the top of a module's own file, whose module the
  allowlist lists. One anywhere else fails, naming its file and line: on an
  item that is not a module, inside a body that is not a module's, at the crate
  root, or in a file that no `mod` reaches. So does an allowlist entry that no
  attribute uses.
- While any module is listed, the root also holds `unsafe_op_in_unsafe_fn` and
  `clippy::undocumented_unsafe_blocks` at `deny` or `forbid`, so every `unsafe`
  block states its proof in a `SAFETY:` comment.
- While any module is listed, the crate also has cargo-fuzz targets that CI
  runs: `fuzz/Cargo.toml` declares a `[[bin]]` whose `path` exists, and a step
  of the workflow's `fuzz` job has `working-directory: fuzz` and runs
  `cargo fuzz run`. cargo-fuzz builds under AddressSanitizer by default, which
  is the point.

# How it reads the source

By tokens, not by lines. Comments and string literals are dropped before
anything is matched, so prose about the attribute, or a doc comment that quotes
it, is not an attribute. The module an attribute sits on is found by walking
the module tree from `src/lib.rs` the way rustc does (`name.rs`, `name/mod.rs`,
a `#[path]` on the declaration), through inline modules and through the bodies
of macro invocations. Every `.rs` file under `src/` that the walk never reaches
is read too, and an attribute found in one fails.

# What this cannot see

- An attribute that a macro builds, or that a proc macro emits.
- A `#[path]` inside a `cfg_attr`, and a lint level set in the manifest's
  `[lints]` table.
- Integration tests, benches and examples: they are crates of their own, which
  the root's attribute does not reach.
"""

from __future__ import annotations

import argparse
import sys
import tempfile
import tomllib
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

# The repository: this script lives in its `ci/` directory.
REPO = Path(__file__).resolve().parent.parent

# The crate root, and the allowlist, relative to the crate.
CRATE_ROOT = Path("src") / "lib.rs"
ALLOWLIST = Path("ci") / "unsafe_allowlist.txt"

# The fuzz rule's inputs: the cargo-fuzz workspace, and the workflow job that
# runs its targets.
FUZZ_DIR = "fuzz"
WORKFLOW = Path(".github") / "workflows" / "ci.yml"
FUZZ_JOB = "fuzz"

# The lint the crate root holds.
UNSAFE_CODE = "unsafe_code"

# The two lints the root holds while any module is listed.
LISTED_LINTS = ("unsafe_op_in_unsafe_fn", "clippy::undocumented_unsafe_blocks")

# The one `cfg_attr` condition under which a root lint still counts as held:
# every build that is not a test build.
NOT_TEST = "not(test)"

# Why an attribute that lowers `unsafe_code` sits on no module.
NOT_A_MODULE = "it sits on an item that is not a module, and only a module is allowlisted"
IN_A_BODY = "it sits inside a body that is not a module's, where no module path names it"
AT_THE_ROOT = "it sits on the crate root, which would let `unsafe` into every module"
UNREACHED = "its file is reached by no `mod` from the crate root, so no module path names it"

# Lint levels, weakest first.
ALLOW, EXPECT, WARN, DENY, FORBID = range(5)
LEVELS = {"allow": ALLOW, "expect": EXPECT, "warn": WARN, "deny": DENY, "forbid": FORBID}

# Token kinds.
IDENT = "ident"  # an identifier or a keyword; a raw identifier without its `r#`
STR = "str"  # the body of a plain or raw string literal, escapes as written
LIT = "lit"  # every other literal, and lifetimes and labels
PUNCT = "punct"  # one punctuation character, delimiters among them

OPENERS = ("(", "[", "{")
CLOSERS = (")", "]", "}")

# The kinds of enclosing delimiter.
MODULE = "module"  # `mod name {`
MACRO = "macro"  # `name! {`: a macro body in item position holds the module's items
OTHER = "other"  # a function body, an `impl`, an expression


@dataclass(frozen=True)
class Token:
    kind: str
    text: str
    line: int


@dataclass(frozen=True)
class Refused:
    """Why an attribute that lowers `unsafe_code` sits on no module."""

    reason: str


@dataclass(frozen=True)
class Setting:
    """One lint level one attribute sets, under its `cfg_attr` conditions."""

    level: int
    lint: str
    conditions: tuple[str, ...]


@dataclass(frozen=True)
class Declared:
    """A `mod name;` item."""

    inline: tuple[str, ...]
    name: str
    path: str | None
    line: int


@dataclass(frozen=True)
class Lowered:
    """An attribute that lowers `unsafe_code`, and where it sits, relative to
    the file's own module."""

    line: int
    on: tuple[str, ...] | Refused


@dataclass
class Scan:
    declared: list[Declared]
    lowered: list[Lowered]
    inner: list[Setting]


@dataclass
class Walked:
    root: list[Setting]
    lowered: list[tuple[Path, int, tuple[str, ...] | Refused]]
    unresolved: list[str]
    reached: list[Path]
    unreached: list[Path]


@dataclass(frozen=True)
class Entry:
    module: tuple[str, ...]
    line: int


# --- Tokens ---------------------------------------------------------------


def at(chars: str, index: int) -> str | None:
    return chars[index] if 0 <= index < len(chars) else None


def is_ascii_digit(c: str | None) -> bool:
    return c is not None and "0" <= c <= "9"


def tokenize(source: str) -> list[Token]:
    """`source` as tokens, with comments and whitespace dropped."""
    chars = source
    tokens: list[Token] = []
    line = 1
    i = 0
    while i < len(chars):
        c = chars[i]
        start = line
        if c == "\n":
            line += 1
            i += 1
        elif c.isspace():
            i += 1
        elif c == "/" and at(chars, i + 1) == "/":
            while i < len(chars) and chars[i] != "\n":
                i += 1
        elif c == "/" and at(chars, i + 1) == "*":
            end, newlines = block_comment(chars, i)
            line += newlines
            i = end
        elif c == '"':
            body, end, newlines = cooked(chars, i + 1)
            tokens.append(Token(STR, body, start))
            line += newlines
            i = end
        elif c == "'":
            end = char_end(chars, i)
            i = end if end is not None else ident_end(chars, i + 1)
            tokens.append(Token(LIT, "", start))
        elif is_ascii_digit(c):
            i = number_end(chars, i)
            tokens.append(Token(LIT, "", start))
        elif c == "_" or c.isalpha():
            end = ident_end(chars, i)
            kind, text, after, newlines = word_token(chars, chars[i:end], end)
            tokens.append(Token(kind, text, start))
            line += newlines
            i = after
        else:
            tokens.append(Token(PUNCT, c, start))
            i += 1
    return tokens


def word_token(chars: str, word: str, end: int) -> tuple[str, str, int, int]:
    """The token an identifier-shaped `word`, ending at `end`, starts: the
    word, the literal it prefixes (`r"…"`, `br#"…"#`, `b"…"`, `c"…"`, `b'…'`),
    or the raw identifier `r#word`. With the index past it and its newlines."""
    following = at(chars, end)
    if word in ("r", "br", "cr") and following in ('"', "#"):
        raw_literal = raw(chars, end)
        if raw_literal is not None:
            body, after, newlines = raw_literal
            if word == "r":
                return STR, body, after, newlines
            return LIT, "", after, newlines
    if word == "r" and following == "#":
        after = ident_end(chars, end + 1)
        return IDENT, chars[end + 1 : after], after, 0
    if word in ("b", "c") and following == '"':
        _, after, newlines = cooked(chars, end + 1)
        return LIT, "", after, newlines
    if word == "b" and following == "'":
        after = char_end(chars, end)
        if after is not None:
            return LIT, "", after, 0
    return IDENT, word, end, 0


def ident_end(chars: str, start: int) -> int:
    i = start
    while i < len(chars) and (chars[i] == "_" or chars[i].isalnum()):
        i += 1
    return i


def number_end(chars: str, start: int) -> int:
    """The index past the number at `start`, suffix and fraction included,
    stopping short of a `..` range."""
    i = start + 1
    while i < len(chars):
        c = chars[i]
        fraction = c == "." and is_ascii_digit(at(chars, i + 1))
        if (c.isascii() and c.isalnum()) or c == "_" or fraction:
            i += 1
        else:
            break
    return i


def block_comment(chars: str, start: int) -> tuple[int, int]:
    """The index past the block comment at `start`, nesting included, and the
    newlines it spans."""
    depth = 0
    newlines = 0
    i = start
    while i < len(chars):
        pair = (chars[i], at(chars, i + 1))
        if pair == ("/", "*"):
            depth += 1
            i += 2
        elif pair == ("*", "/"):
            depth = max(depth - 1, 0)
            i += 2
            if depth == 0:
                return i, newlines
        else:
            if chars[i] == "\n":
                newlines += 1
            i += 1
    return i, newlines


def cooked(chars: str, start: int) -> tuple[str, int, int]:
    """A `"…"` literal's body from `start`, past its opening quote: the body,
    the index past the closing quote, and the newlines it spans."""
    body = []
    newlines = 0
    i = start
    while i < len(chars):
        c = chars[i]
        if c == '"':
            return "".join(body), i + 1, newlines
        if c == "\\":
            body.append(c)
            i += 1
            if i < len(chars):
                if chars[i] == "\n":
                    newlines += 1
                body.append(chars[i])
                i += 1
            continue
        if c == "\n":
            newlines += 1
        body.append(c)
        i += 1
    return "".join(body), i, newlines


def raw(chars: str, start: int) -> tuple[str, int, int] | None:
    """A raw literal from `start`, at its first `#` or its opening quote: the
    body, the index past it, and its newlines. `None` when it opens none."""
    i = start
    hashes = 0
    while at(chars, i) == "#":
        hashes += 1
        i += 1
    if at(chars, i) != '"':
        return None
    i += 1
    body = []
    newlines = 0
    while i < len(chars):
        c = chars[i]
        if c == '"' and all(at(chars, i + k) == "#" for k in range(1, hashes + 1)):
            return "".join(body), i + 1 + hashes, newlines
        if c == "\n":
            newlines += 1
        body.append(c)
        i += 1
    return "".join(body), i, newlines


def char_end(chars: str, quote: int) -> int | None:
    """The index past the character literal whose quote is at `quote`, or
    `None` when that quote opens a lifetime or a label."""
    first, second = at(chars, quote + 1), at(chars, quote + 2)
    if first == "\\":
        i = quote + 3
        while i < len(chars):
            if chars[i] == "'":
                return i + 1
            i += 1
        return i
    if first is not None and second == "'":
        return quote + 3
    return None


# --- Attributes -----------------------------------------------------------


def is_punct(tokens: list[Token], index: int, text: str) -> bool:
    return 0 <= index < len(tokens) and tokens[index].kind == PUNCT and tokens[index].text == text


def is_word(token: Token, word: str) -> bool:
    return token.kind == IDENT and token.text == word


def word_at(tokens: list[Token], index: int) -> str | None:
    if 0 <= index < len(tokens) and tokens[index].kind == IDENT:
        return tokens[index].text
    return None


def closing(tokens: list[Token], open_at: int) -> int | None:
    """The index of the delimiter that closes the one at `open_at`. Every kind
    is counted, so a `]` inside parentheses closes no bracket."""
    depth = 0
    for index in range(open_at, len(tokens)):
        token = tokens[index]
        if token.kind != PUNCT:
            continue
        if token.text in OPENERS:
            depth += 1
        elif token.text in CLOSERS:
            depth -= 1
            if depth < 0:
                return None
            if depth == 0:
                return index
    return None


def split_commas(tokens: list[Token]) -> list[list[Token]]:
    """`tokens` split at the commas outside any delimiter, empty pieces
    dropped."""
    pieces = []
    depth = 0
    start = 0
    for index, token in enumerate(tokens):
        if token.kind != PUNCT:
            continue
        if token.text in OPENERS:
            depth += 1
        elif token.text in CLOSERS:
            depth = max(depth - 1, 0)
        elif token.text == "," and depth == 0:
            pieces.append(tokens[start:index])
            start = index + 1
    pieces.append(tokens[start:])
    return [piece for piece in pieces if piece]


def spelled(tokens: list[Token]) -> str:
    """`tokens` written back without whitespace: enough to compare a
    `cfg_attr` condition or a lint path."""
    out = []
    for token in tokens:
        if token.kind == STR:
            out.append(f'"{token.text}"')
        elif token.kind == LIT:
            out.append("?")
        else:
            out.append(token.text)
    return "".join(out)


def call(tokens: list[Token], name: str) -> list[Token] | None:
    """The tokens inside `name(…)` when `tokens` is exactly that."""
    if not tokens or not is_word(tokens[0], name) or not is_punct(tokens, 1, "("):
        return None
    close = closing(tokens, 1)
    if close is None or close + 1 != len(tokens):
        return None
    return tokens[2:close]


def settings(attribute: list[Token]) -> list[Setting]:
    """Every lint level that an attribute, the tokens between its brackets,
    sets."""
    found: list[Setting] = []
    collect_settings(attribute, [], found)
    return found


def collect_settings(attribute: list[Token], conditions: list[str], found: list[Setting]) -> None:
    inner = call(attribute, "cfg_attr")
    if inner is not None:
        pieces = split_commas(inner)
        if pieces:
            conditions.append(spelled(pieces[0]))
            for nested in pieces[1:]:
                collect_settings(nested, conditions, found)
            conditions.pop()
        return
    if not attribute or attribute[0].kind != IDENT:
        return
    word = attribute[0].text
    level = LEVELS.get(word)
    inner = call(attribute, word)
    if level is None or inner is None:
        return
    for piece in split_commas(inner):
        # `reason = "…"` names no lint.
        if any(token.kind == PUNCT and token.text == "=" for token in piece):
            continue
        found.append(Setting(level, spelled(piece), tuple(conditions)))


def held(found: list[Setting], lint: str) -> int | None:
    """The strongest level at which `found` holds `lint` in every build that
    is not a test build, when that level is `deny` or `forbid`."""
    levels = [
        setting.level
        for setting in found
        if setting.lint == lint
        and setting.conditions in ((), (NOT_TEST,))
        and setting.level in (DENY, FORBID)
    ]
    return max(levels) if levels else None


def missing_listed_lints(root: list[Setting]) -> list[str]:
    """The lints of `LISTED_LINTS` that `root` does not hold."""
    return [lint for lint in LISTED_LINTS if held(root, lint) is None]


def attribute_at(tokens: list[Token], index: int) -> tuple[list[Token], bool, int] | None:
    """The attribute at `index`, if one starts there: the tokens between its
    brackets, whether it is inner, and the index past it."""
    if not is_punct(tokens, index, "#"):
        return None
    inner = is_punct(tokens, index + 1, "!")
    open_at = index + 2 if inner else index + 1
    if not is_punct(tokens, open_at, "["):
        return None
    close = closing(tokens, open_at)
    if close is None:
        return None
    return tokens[open_at + 1 : close], inner, close + 1


def path_value(attribute: list[Token]) -> str | None:
    """The value of `path = "…"`, when `attribute` is exactly that."""
    if (
        len(attribute) == 3
        and is_word(attribute[0], "path")
        and is_punct(attribute, 1, "=")
        and attribute[2].kind == STR
    ):
        return attribute[2].text
    return None


def inline_modules(frames: list[tuple[str, str | None]]) -> tuple[str, ...]:
    return tuple(name for kind, name in frames if kind == MODULE and name is not None)


def inner_target(frames: list[tuple[str, str | None]]) -> tuple[str, ...] | Refused:
    """The module an inner attribute inside `frames` sits on, relative to the
    file's own module."""
    if not frames:
        return ()
    if frames[-1][0] == MODULE and all(kind != OTHER for kind, _ in frames):
        return inline_modules(frames)
    return Refused(IN_A_BODY)


def scan(tokens: list[Token]) -> Scan:
    """One file's `mod` declarations, the attributes in it that lower
    `unsafe_code` and what each sits on, and its top-level inner attributes.

    An outer attribute sits on the first token after it that is neither
    another attribute nor a visibility: a `mod` there makes it a module's
    attribute, and anything else does not."""
    out = Scan([], [], [])
    frames: list[tuple[str, str | None]] = []
    # Outer attributes waiting for their item: line, whether it lowers the
    # lint, and its `#[path]` value.
    pending: list[tuple[int, bool, str | None]] = []
    i = 0
    while i < len(tokens):
        token = tokens[i]
        attribute = attribute_at(tokens, i)
        if attribute is not None:
            body, inner, after = attribute
            found = settings(body)
            lowers = any(s.lint == UNSAFE_CODE and s.level in (ALLOW, EXPECT, WARN) for s in found)
            if inner:
                if lowers:
                    out.lowered.append(Lowered(token.line, inner_target(frames)))
                if not frames:
                    out.inner.extend(found)
            else:
                pending.append((token.line, lowers, path_value(body)))
            i = after
            continue
        if is_word(token, "pub"):
            i += 1
            if is_punct(tokens, i, "("):
                close = closing(tokens, i)
                i = len(tokens) if close is None else close + 1
            continue
        module = word_at(tokens, i + 1) if is_word(token, "mod") else None
        if pending or module is not None:
            item_level = all(kind != OTHER for kind, _ in frames)
            inline = inline_modules(frames)
            path = next((value for _, _, value in pending if value is not None), None)
            for line, lowers, _ in pending:
                if not lowers:
                    continue
                if module is not None and item_level:
                    on: tuple[str, ...] | Refused = inline + (module,)
                elif module is not None:
                    on = Refused(IN_A_BODY)
                else:
                    on = Refused(NOT_A_MODULE)
                out.lowered.append(Lowered(line, on))
            pending.clear()
            if module is not None:
                if is_punct(tokens, i + 2, ";"):
                    if item_level:
                        out.declared.append(Declared(inline, module, path, token.line))
                    i += 3
                elif is_punct(tokens, i + 2, "{"):
                    frames.append((MODULE, module))
                    i += 3
                else:
                    i += 2
                continue
        if token.kind == PUNCT and token.text in OPENERS:
            invoked = is_punct(tokens, i - 1, "!")
            frames.append((MACRO if invoked else OTHER, None))
        elif token.kind == PUNCT and token.text in CLOSERS:
            if frames:
                frames.pop()
        i += 1
    return out


# --- The module walk ------------------------------------------------------


def resolve(file: Path, owns_dir: bool, declared: Declared) -> tuple[Path, bool] | str:
    """The file a `mod name;` in `file` names, and whether that file keeps its
    own submodules beside it; or why there is none."""
    directory = file.parent
    if declared.path is not None:
        if declared.inline:
            return (
                f"`#[path]` on `mod {declared.name}` inside an inline module, which "
                "this check does not follow"
            )
        return directory / declared.path, True
    base = directory if owns_dir else directory / file.stem
    for part in declared.inline:
        base = base / part
    flat = base / f"{declared.name}.rs"
    if flat.is_file():
        return flat, False
    nested = base / declared.name / "mod.rs"
    if nested.is_file():
        return nested, True
    return f"`mod {declared.name}` is neither {flat} nor {nested}"


def walk(crate_root: Path) -> Walked:
    """The crate's module tree from `crate_root`, then every `.rs` file under
    the root's directory that the tree did not reach.

    A file loaded as `name.rs` keeps its submodules in a directory of its own
    name; the root, a `mod.rs` and a file named by `#[path]` keep theirs
    beside them."""
    walked = Walked([], [], [], [], [])
    seen: set[Path] = set()
    queue: list[tuple[Path, tuple[str, ...], bool]] = [(crate_root, (), True)]
    while queue:
        file, module, owns_dir = queue.pop()
        key = file.resolve()
        if key in seen:
            continue
        seen.add(key)
        scanned = scan(tokenize(file.read_text(encoding="utf-8")))
        walked.reached.append(file)
        if file == crate_root:
            walked.root = scanned.inner
        for lowered in scanned.lowered:
            on = lowered.on
            if not isinstance(on, Refused):
                full = module + on
                on = full if full else Refused(AT_THE_ROOT)
            walked.lowered.append((file, lowered.line, on))
        for declared in scanned.declared:
            resolved = resolve(file, owns_dir, declared)
            if isinstance(resolved, str):
                walked.unresolved.append(f"{file}:{declared.line}: {resolved}")
                continue
            child, child_owns_dir = resolved
            queue.append((child, module + declared.inline + (declared.name,), child_owns_dir))
    for file in sorted(crate_root.parent.rglob("*.rs")):
        if file.resolve() in seen:
            continue
        walked.unreached.append(file)
        for lowered in scan(tokenize(file.read_text(encoding="utf-8"))).lowered:
            walked.lowered.append((file, lowered.line, Refused(UNREACHED)))
    return walked


# --- The allowlist and the check ------------------------------------------


def is_identifier(part: str) -> bool:
    """Whether `part` is one segment of a module path: an identifier, and not
    a path keyword."""
    if part in ("", "crate", "self", "super"):
        return False
    if not (part[0] == "_" or part[0].isalpha()):
        return False
    return all(c == "_" or c.isalnum() for c in part)


def parse_allowlist(text: str) -> list[Entry]:
    """One module path per line, `a::b` from the crate root; `#` to the end of
    a line is a comment, and blank lines are skipped. An entry listed twice is
    refused, because one of the two lines is a mistake."""
    entries: list[Entry] = []
    for line, raw_line in enumerate(text.splitlines(), start=1):
        content = raw_line.split("#", 1)[0].strip()
        if not content:
            continue
        fields = content.split()
        if len(fields) != 1:
            raise ValueError(f"line {line}: expected one module path, found `{content}`")
        module = tuple(fields[0].split("::"))
        if not all(is_identifier(part) for part in module):
            raise ValueError(
                f"line {line}: `{fields[0]}` is not a module path of the form `a::b`, "
                "with no leading `crate::`"
            )
        if any(entry.module == module for entry in entries):
            raise ValueError(f"line {line}: `{fields[0]}` is listed twice")
        entries.append(Entry(module, line))
    return entries


def shown(repo: Path, path: Path) -> str:
    try:
        return path.relative_to(repo).as_posix()
    except ValueError:
        return path.as_posix()


def check(repo: Path, allowlist: str) -> tuple[list[str], list[Entry], Walked | None]:
    """The policy's failures for the crate under `repo`, the allowlist's
    entries, and what the walk read."""
    try:
        entries = parse_allowlist(allowlist)
    except ValueError as why:
        return [f"{ALLOWLIST.as_posix()}: {why}"], [], None
    crate_root = repo / CRATE_ROOT
    walked = walk(crate_root)
    failures: list[str] = []
    for why in walked.unresolved:
        failures.append(
            f"{why}\n  The module walk cannot follow this declaration, so it cannot say "
            "what that module holds."
        )
    if held(walked.root, UNSAFE_CODE) is None:
        failures.append(
            f"{CRATE_ROOT.as_posix()}: the crate root carries neither "
            "`#![forbid(unsafe_code)]` nor `#![deny(unsafe_code)]`.\n  It holds one, "
            "unconditionally or as `#![cfg_attr(not(test), …)]`; no other condition "
            "counts, because it leaves some build that is not a test build without the lint."
        )
    used = [False] * len(entries)
    for file, line, on in walked.lowered:
        site = f"{shown(repo, file)}:{line}"
        if isinstance(on, Refused):
            failures.append(
                f"{site}: an attribute lowers `unsafe_code`, and {on.reason}.\n  `allow`, "
                "`expect` and `warn` of it may sit only on a `mod` item, or at the top of a "
                f"module's own file, whose module {ALLOWLIST.as_posix()} lists."
            )
            continue
        listed = next((k for k, entry in enumerate(entries) if entry.module == on), None)
        if listed is None:
            failures.append(
                f"{site}: an attribute lowers `unsafe_code` on `{'::'.join(on)}`, which "
                f"{ALLOWLIST.as_posix()} does not list.\n  List the module there in the change "
                "that brings its `unsafe`, or remove the attribute."
            )
        else:
            used[listed] = True
    if entries:
        for lint in missing_listed_lints(walked.root):
            failures.append(
                f"{CRATE_ROOT.as_posix()}: a module is allowlisted, and the crate root does not "
                f"hold `{lint}` at `deny` or `forbid`.\n  A crate with `unsafe` in it holds both "
                "`unsafe_op_in_unsafe_fn` and `clippy::undocumented_unsafe_blocks`, so every "
                "`unsafe` block states its proof."
            )
    for entry, was_used in zip(entries, used):
        if not was_used:
            failures.append(
                f"{ALLOWLIST.as_posix()}:{entry.line}: `{'::'.join(entry.module)}` is listed, "
                "and no attribute lowers `unsafe_code` on that module.\n  Delete the entry: it "
                "vouches for nothing."
            )
    return failures, entries, walked


# --- The fuzz rule --------------------------------------------------------


def indentation(line: str) -> int:
    """How many characters of leading whitespace `line` has."""
    return len(line) - len(line.lstrip())


def fuzzed_dirs(workflow: str, job: str) -> list[str]:
    """The `working-directory` of each step of `job` in `workflow` whose script
    runs `cargo fuzz run`.

    It reads the YAML by indentation, which is all this needs: the job is the
    block under `  <job>:`, up to the next line indented two spaces or less,
    and its steps are the `- ` items at the shallowest indentation inside it. A
    step that only lists targets, or that runs them from another directory,
    does not count."""
    lines = workflow.splitlines()
    header = f"  {job}:"
    start = next((i for i, line in enumerate(lines) if line.rstrip() == header), None)
    if start is None:
        return []
    body: list[str] = []
    for line in lines[start + 1 :]:
        if line.strip() and indentation(line) <= 2:
            break
        body.append(line)
    items = [indentation(line) for line in body if line.lstrip().startswith("- ")]
    if not items:
        return []
    item = min(items)
    steps: list[list[str]] = []
    for line in body:
        if indentation(line) == item and line.lstrip().startswith("- "):
            steps.append([])
        if steps:
            steps[-1].append(line)
    dirs = []
    for step in steps:
        if not any("cargo fuzz run" in line for line in step):
            continue
        for line in step:
            text = line.lstrip()
            while text.startswith("- "):
                text = text[2:]
            if text.startswith("working-directory:"):
                dirs.append(text[len("working-directory:") :].strip().strip("'\""))
                break
    return dirs


def fuzz_targets(manifest: str) -> list[str]:
    """The `path` of every `[[bin]]` table of a cargo-fuzz manifest: the
    targets it declares."""
    bins = tomllib.loads(manifest).get("bin", [])
    if not isinstance(bins, list):
        return []
    return [
        target["path"]
        for target in bins
        if isinstance(target, dict) and isinstance(target.get("path"), str)
    ]


def fuzz_rule(repo: Path, crate: str = ".", workflow_path: Path = WORKFLOW) -> tuple[list[str], int]:
    """The fuzz rule's failures for the crate in the directory `crate` of the
    repository at `repo`, and how many declared targets have a source."""
    failures: list[str] = []
    fuzz_dir = (Path(crate) / FUZZ_DIR).as_posix()
    fuzz = repo / fuzz_dir
    manifest = fuzz / "Cargo.toml"
    try:
        declared = fuzz_targets(manifest.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError):
        declared = []
    present = sum(1 for path in declared if (fuzz / path).is_file())
    if present == 0:
        failures.append(
            f"a module is allowlisted, and {fuzz_dir}/Cargo.toml declares no `[[bin]]` whose "
            "`path` exists.\n  A crate with `unsafe` in it is fuzzed under AddressSanitizer; "
            "give it targets in the change that lists the module."
        )
    try:
        workflow = (repo / workflow_path).read_text(encoding="utf-8")
    except OSError:
        workflow = ""
    if fuzz_dir not in fuzzed_dirs(workflow, FUZZ_JOB):
        failures.append(
            f"a module is allowlisted, and no step of {workflow_path.as_posix()}'s `{FUZZ_JOB}` "
            f"job has `working-directory: {fuzz_dir}` and runs `cargo fuzz run`.\n  Targets that "
            "no job runs fuzz nothing."
        )
    return failures, present


# --- The selftest ---------------------------------------------------------


@contextmanager
def scratch_tree(files: dict[str, str]) -> Iterator[Path]:
    """A repository holding `files`, by path, for the length of a case."""
    with tempfile.TemporaryDirectory(prefix="memslab-unsafe-check-") as directory:
        repo = Path(directory)
        for name, text in files.items():
            path = repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        yield repo


def lowered_in(source: str) -> list[tuple[int, tuple[str, ...] | Refused]]:
    return [(lowered.line, lowered.on) for lowered in scan(tokenize(source)).lowered]


def declared_in(source: str) -> list[str]:
    return [declared.name for declared in scan(tokenize(source)).declared]


def differs(what: str, got: object, want: object) -> str | None:
    return None if got == want else f"{what}: got {got!r}, wanted {want!r}"


def walked_lowered(repo: Path, walked: Walked) -> list[tuple[str, int, tuple[str, ...] | Refused]]:
    return [(shown(repo, file), line, on) for file, line, on in walked.lowered]


def root_settings(source: str) -> list[Setting]:
    return scan(tokenize(source)).inner


FULL_ROOT = (
    "#![deny(unsafe_code)]\n#![forbid(unsafe_op_in_unsafe_fn)]\n"
    "#![deny(clippy::undocumented_unsafe_blocks)]\n"
)


def case_line_comment() -> str | None:
    source = "// #[allow(unsafe_code)]\nmod a;\n"
    return differs("lowered", lowered_in(source), []) or differs(
        "declared", declared_in(source), ["a"]
    )


def case_block_comment() -> str | None:
    source = (
        "/* #[allow(unsafe_code)] */ mod a;\n"
        "/* /* #[allow(unsafe_code)] */ #[allow(unsafe_code)] */ mod b;\n"
    )
    return differs("lowered", lowered_in(source), []) or differs(
        "declared", declared_in(source), ["a", "b"]
    )


def case_string_literal() -> str | None:
    source = (
        'const S: &str = "#[allow(unsafe_code)]";\n'
        'const R: &str = r#"#[allow(unsafe_code)] mod r;"#;\n'
        'const B: &[u8] = b"#[allow(unsafe_code)]";\n'
    )
    return differs("lowered", lowered_in(source), []) or differs(
        "declared", declared_in(source), []
    )


def case_outer_attribute() -> str | None:
    return differs("lowered", lowered_in("#[allow(unsafe_code)]\nmod heap;\n"), [(1, ("heap",))])


def case_inner_attribute() -> str | None:
    files = {
        "src/lib.rs": "#![deny(unsafe_code)]\nmod heap;\n",
        "src/heap.rs": "#![allow(unsafe_code)]\n\npub fn f() {}\n",
    }
    with scratch_tree(files) as repo:
        walked = walk(repo / CRATE_ROOT)
        return differs("lowered", walked_lowered(repo, walked), [("src/heap.rs", 1, ("heap",))])


def case_on_a_function() -> str | None:
    return differs(
        "lowered", lowered_in("#[allow(unsafe_code)]\nfn f() {}\n"), [(1, Refused(NOT_A_MODULE))]
    )


def case_at_the_root() -> str | None:
    with scratch_tree({"src/lib.rs": "#![allow(unsafe_code)]\n"}) as repo:
        walked = walk(repo / CRATE_ROOT)
        return differs(
            "lowered", walked_lowered(repo, walked), [("src/lib.rs", 1, Refused(AT_THE_ROOT))]
        )


def case_deny_and_forbid() -> str | None:
    source = "#[deny(unsafe_code)] mod a;\n#[forbid(unsafe_code)] mod b;\n"
    return differs("lowered", lowered_in(source), []) or differs(
        "declared", declared_in(source), ["a", "b"]
    )


def case_lowering_levels() -> str | None:
    source = (
        "#[warn(unsafe_code)] mod a;\n"
        "#[expect(unsafe_code)] mod b;\n"
        "#[cfg_attr(test, allow(unsafe_code))] mod c;\n"
    )
    return differs("lowered", lowered_in(source), [(1, ("a",)), (2, ("b",)), (3, ("c",))])


def case_root_holds() -> str | None:
    for source, want in (
        ("#![deny(unsafe_code)]\n", DENY),
        ("#![forbid(unsafe_code)]\n", FORBID),
        ("#![cfg_attr(not(test), deny(unsafe_code))]\n", DENY),
    ):
        problem = differs(source.strip(), held(root_settings(source), UNSAFE_CODE), want)
        if problem:
            return problem
    return None


def case_root_other_condition() -> str | None:
    source = '#![cfg_attr(feature = "x", deny(unsafe_code))]\n'
    return differs(source.strip(), held(root_settings(source), UNSAFE_CODE), None)


def case_listed_lints() -> str | None:
    for source, want in (
        (
            "#![forbid(unsafe_op_in_unsafe_fn)]\n#![deny(clippy::undocumented_unsafe_blocks)]\n",
            [],
        ),
        (
            "#![forbid(unsafe_op_in_unsafe_fn)]\n"
            "#![deny(\n  clippy::undocumented_unsafe_blocks,\n"
            "  clippy::multiple_unsafe_ops_per_block\n)]\n",
            [],
        ),
        ("#![forbid(unsafe_op_in_unsafe_fn)]\n", ["clippy::undocumented_unsafe_blocks"]),
        ("#![deny(clippy::undocumented_unsafe_blocks)]\n", ["unsafe_op_in_unsafe_fn"]),
        (
            "#![warn(unsafe_op_in_unsafe_fn)]\n#![deny(clippy::undocumented_unsafe_blocks)]\n",
            ["unsafe_op_in_unsafe_fn"],
        ),
    ):
        problem = differs(
            repr(source), missing_listed_lints(root_settings(source)), want
        )
        if problem:
            return problem
    return None


def case_walk() -> str | None:
    files = {
        "src/lib.rs": (
            "mod a;\nmod b;\n#[path = \"x.rs\"]\nmod c;\nmod d {\n  mod e;\n}\n"
            "cfg_alloc! {\n  mod f;\n}\n"
        ),
        "src/a.rs": "",
        "src/b/mod.rs": "",
        "src/x.rs": "",
        "src/d/e.rs": "",
        "src/f.rs": "",
    }
    with scratch_tree(files) as repo:
        walked = walk(repo / CRATE_ROOT)
        reached = sorted(shown(repo, file) for file in walked.reached)
        want = sorted(files)
        return (
            differs("reached", reached, want)
            or differs("unreached", walked.unreached, [])
            or differs("unresolved", walked.unresolved, [])
        )


def case_unreached() -> str | None:
    files = {
        "src/lib.rs": "#![deny(unsafe_code)]\n",
        "src/orphan.rs": "#![allow(unsafe_code)]\n",
    }
    with scratch_tree(files) as repo:
        walked = walk(repo / CRATE_ROOT)
        return differs(
            "lowered", walked_lowered(repo, walked), [("src/orphan.rs", 1, Refused(UNREACHED))]
        )


def case_allowlist_format() -> str | None:
    parsed = [entry.module for entry in parse_allowlist("traits\n# c\nheap\n")]
    problem = differs("entries", parsed, [("traits",), ("heap",)])
    if problem:
        return problem
    for refused in ("traits heap\n", "crate::heap\n", "a::::b\n", "1a\n", "heap\nheap\n"):
        try:
            parse_allowlist(refused)
        except ValueError:
            continue
        return f"{refused!r} was accepted"
    return None


def case_unused_entry() -> str | None:
    with scratch_tree({"src/lib.rs": FULL_ROOT}) as repo:
        clean, _, _ = check(repo, "")
        if clean:
            return f"the tree fails with an empty allowlist: {clean}"
        failures, _, _ = check(repo, "heap\n")
        if len(failures) != 1 or "`heap` is listed" not in failures[0]:
            return f"wanted one failure naming `heap`, got {failures}"
    return None


FUZZ_WORKFLOW = """\
jobs:
  fuzz:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - name: Every fuzz target
        working-directory: fuzz
        run: |
          for target in $(cargo fuzz list); do
            cargo fuzz run "$target"
          done
      - name: listed only
        working-directory: elsewhere
        run: cargo fuzz list
      - working-directory: canary
        run: cargo fuzz run heap_ops
  # the next job's comment
  no-panic:
    steps:
      - working-directory: not-fuzz
        run: cargo fuzz run x
"""

FUZZ_MANIFEST = """\
[package]
name = "x-fuzz"
path = "not-a-bin.rs"

[[bin]]
name = "a"
path = "fuzz_targets/a.rs"
test = false

[[bin]]
name = "b"
path = "fuzz_targets/b.rs"

[workspace]
"""


def case_fuzz_step() -> str | None:
    problem = differs("dirs", fuzzed_dirs(FUZZ_WORKFLOW, FUZZ_JOB), ["fuzz", "canary"])
    if problem:
        return problem
    problem = differs("another job", fuzzed_dirs(FUZZ_WORKFLOW, "no-panic"), ["not-fuzz"])
    if problem:
        return problem
    unrun = FUZZ_WORKFLOW.replace("working-directory: fuzz\n", "working-directory: other\n")
    files = {
        "fuzz/Cargo.toml": FUZZ_MANIFEST,
        "fuzz/fuzz_targets/a.rs": "",
        "fuzz/fuzz_targets/b.rs": "",
        ".github/workflows/ci.yml": unrun,
    }
    with scratch_tree(files) as repo:
        failures, present = fuzz_rule(repo)
        if present != 2 or len(failures) != 1 or f"`{FUZZ_JOB}` job" not in failures[0]:
            return f"a workflow that runs no target from fuzz/: wanted one failure, got {failures}"
    return None


def case_fuzz_manifest() -> str | None:
    problem = differs("paths", fuzz_targets(FUZZ_MANIFEST), ["fuzz_targets/a.rs", "fuzz_targets/b.rs"])
    if problem:
        return problem
    files = {
        "fuzz/Cargo.toml": FUZZ_MANIFEST,
        "fuzz/fuzz_targets/a.rs": "",
        ".github/workflows/ci.yml": FUZZ_WORKFLOW,
    }
    with scratch_tree(files) as repo:
        failures, present = fuzz_rule(repo)
        if failures or present != 1:
            return f"one of two sources present: wanted no failure and 1 target, got {failures}, {present}"
    files.pop("fuzz/fuzz_targets/a.rs")
    with scratch_tree(files) as repo:
        failures, present = fuzz_rule(repo)
        if present != 0 or len(failures) != 1 or "[[bin]]" not in failures[0]:
            return f"no source present: wanted one failure naming [[bin]], got {failures}"
    return None


CASES = (
    ("a lint name in a line comment is no attribute", case_line_comment),
    ("a lint name in a block comment is no attribute", case_block_comment),
    ("a lint name in a string literal is no attribute", case_string_literal),
    ("an outer attribute names the module it sits on", case_outer_attribute),
    ("an inner attribute names its own module", case_inner_attribute),
    ("an attribute on a function is refused", case_on_a_function),
    ("an attribute at the crate root is refused", case_at_the_root),
    ("deny and forbid do not lower the lint", case_deny_and_forbid),
    ("allow, warn and expect lower it, bare or in cfg_attr", case_lowering_levels),
    ("a root holds unsafe_code at deny, forbid, or deny outside tests", case_root_holds),
    ("a root under another cfg_attr condition does not hold it", case_root_other_condition),
    ("a listed crate holds both unsafe lints at deny or forbid", case_listed_lints),
    ("the walk follows name.rs, name/mod.rs, #[path] and macro bodies", case_walk),
    ("an attribute in an unreached file is refused", case_unreached),
    ("the allowlist is a module path per line, with # comments", case_allowlist_format),
    ("an allowlist entry no attribute uses is an error", case_unused_entry),
    ("a fuzz step is found by its working directory and its command", case_fuzz_step),
    (
        "a fuzz manifest declares its targets in [[bin]] tables whose sources exist",
        case_fuzz_manifest,
    ),
)


def selftest() -> int:
    """Run every case, and say which ones miss."""
    misses = []
    for label, case in CASES:
        try:
            problem = case()
        except Exception as error:  # a case that raises has missed
            problem = f"raised {error!r}"
        if problem is None:
            print(f"  ok  {label}")
        else:
            print(f"  MISS  {label}")
            misses.append(f"{label}: {problem}")
    if misses:
        print(f"\n{len(misses)} selftest case(s) wrong:\n")
        for miss in misses:
            print(f"* {miss}")
        return 1
    print(f"\nall {len(CASES)} selftest cases behave as claimed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Hold memslab to its unsafe-code policy.")
    parser.add_argument(
        "--selftest", action="store_true", help="hold the reader to hand-written cases instead"
    )
    parser.add_argument(
        "--crate", default=".", metavar="DIR", help="the crate's directory, instead of the root"
    )
    parser.add_argument(
        "--workflow",
        default=WORKFLOW,
        type=Path,
        metavar="PATH",
        help="the workflow that runs the crate's fuzz targets",
    )
    args = parser.parse_args()
    if args.selftest:
        return selftest()
    crate = REPO / args.crate
    allowlist = (crate / ALLOWLIST).read_text(encoding="utf-8")
    failures, entries, walked = check(crate, allowlist)
    if walked is not None:
        print(
            f"read {len(walked.reached)} file(s) from {CRATE_ROOT.as_posix()}, and "
            f"{len(walked.unreached)} more under src/ that no `mod` reaches; "
            f"{len(walked.lowered)} attribute(s) lower `unsafe_code`"
        )
    if entries:
        fuzz_failures, targets = fuzz_rule(REPO, args.crate, args.workflow)
        failures.extend(fuzz_failures)
        print(
            f"fuzz rule: {targets} cargo-fuzz target(s) in {args.crate}/{FUZZ_DIR}/Cargo.toml, "
            f"for the `{FUZZ_JOB}` job of {args.workflow}"
        )
    if failures:
        print(f"\n**unsafe policy check failed:** {len(failures)} problem(s)\n")
        for failure in failures:
            print(f"* {failure}")
        return 1
    names = sorted("::".join(entry.module) for entry in entries)
    listed = f": {', '.join(names)}" if names else ""
    print(f"unsafe policy holds: {len(names)} allowlisted modules{listed}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
