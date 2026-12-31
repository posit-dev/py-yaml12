# yaml12 0.3.0 (2026-12-31)

## Installation

- Building from source now requires Rust 1.90 or newer. The package uses
  upstream Saphyr for parsing and loading YAML.

## Parsing

- `parse_yaml()` and `read_yaml()` accept handlers for `!!int`, `!!float`,
  `!!bool`, `!!null`, and `!!str`. These receive the decoded scalar text
  for implicit and explicit tags, including mapping keys. For example,
  `handlers={"!!float": Decimal}` preserves decimal precision and
  `handlers={"!!int": str}` keeps every digit of a large identifier.

- `parse_yaml()` and `read_yaml()` raise `ValueError` on duplicate keys
  before calling handlers. This includes equivalent keys such as `key`
  and `"key"`. Keys that compare equal after conversion to Python, such
  as `true` and `1`, also raise an error. Previously a later value could
  silently replace an earlier one.

- Explicit scalar tags take precedence over quotes, so `!!int "0x10"`
  reads as `16`. A tag on the wrong kind of node, such as `!!int [1, 2]`,
  raises `ValueError`. A bare `!` returns the default type unless a
  handler for `"!"` is registered. For example, `! 12` reads as `"12"`.

- Handlers match resolved tag names. For example, `"gizmo"` matches
  `!<gizmo>` and `"!gizmo"` matches `!gizmo`. `Yaml.tag` keeps `!<gizmo>`
  distinct from `!gizmo` and `!<!!null>` distinct from `!!null`. Tag names
  support percent-encoded UTF-8, including three- and four-byte characters.

- The readers reject trailing content such as `[a] extra` and treat
  malformed numbers such as `0x-1` as strings.

- Readers reject unescaped characters outside YAML's printable range.
  The writers escape these characters so strings round-trip.

- Up to 256 block collections may be open at once. Alias expansion is
  limited to 100,000 added nodes across the requested documents and
  a nesting depth of 512.

## Formatting

- `format_yaml()` and `write_yaml()` reject keys that would produce the
  same YAML key, such as `"x"` and `Yaml("x", "!!str")`. They resolve
  built-in tags before writing and reject invalid tagged values such as
  `Yaml(1.0, "!!int")`.

- Strings containing a byte order mark (U+FEFF) are always quoted,
  including multiline strings and strings that would otherwise wrap.
  The writers escape next line (U+0085), line separator (U+2028), and
  paragraph separator (U+2029) as `\N`, `\L`, and `\P`.

## Documentation

- The user guide explains how to convert between ISO date strings and
  `datetime.date` objects. The `!!timestamp` handler example now converts
  timestamps with an offset to UTC.

# yaml12 0.2.1 (2026-11-14)

## Documentation

- The `Yaml` docstring and type stub now describe the class's two purposes,
  its constructor arguments, and its `value` and `tag` properties.

## Installation

- Prebuilt wheels now include free-threaded CPython 3.15 (`cp315t`) for
  the same platforms as the CPython 3.14 free-threaded wheels. Stable ABI
  (`abi3`) wheels cannot be loaded by free-threaded builds, so each
  free-threaded CPython version needs its own wheel. Free-threading support
  is currently beta.

# yaml12 0.2.0 (2026-08-25)

## Formatting

- `format_yaml()` and `write_yaml()` now produce more human-readable YAML while
  preserving exact round trips:

  - The new integer `width` argument defaults to 80 columns and wraps long
    strings at safe word boundaries. Pass `None` to disable wrapping.

  - Strings are emitted without quotes when YAML 1.2 permits. Strings that the
    core schema would read as null, a boolean, or a number remain quoted,
    including arbitrary-sized decimal, octal, and hexadecimal integer strings.

  - Multiline strings use readable folded or literal block styles when
    possible. Paragraph breaks, leading whitespace, empty lines, trailing
    newlines, and embedded document markers round-trip unchanged. Other
    multiline strings use a quoted fallback.

- Mapping keys longer than YAML's 1,024-character simple-key limit now use
  explicit key syntax.

- Non-finite floats now use the canonical spellings `.Inf`, `-.Inf`, and
  `.NaN` while continuing to round-trip as floats.

- `write_yaml()` and `format_yaml(..., multi=True)` no longer add optional
  document end (`...`) markers. Written documents still begin with `---` and
  end with a newline.

## Parsing and file handling

- By default, `parse_yaml()` and `read_yaml()` now preserve tags in the
  `tag:yaml.org,2002:` namespace that are not converted to built-in Python
  values in a `Yaml` wrapper. Explicit handlers still run when supplied.

- The parser now accepts and ignores reserved directives such as `%***`, and
  treats indented `---` text as part of a multiline plain scalar.

- `write_yaml()` gains an `append` argument for adding complete YAML documents
  to a filesystem path. Its default behavior still replaces the file.
  `read_yaml()` and `write_yaml()` also expand paths beginning with `~` using
  `os.path.expanduser()`.

## Installation

- Prebuilt wheels now include Intel macOS, Windows ARM64, and CPython 3.14
  free-threaded builds. Free-threading support is currently beta. Source builds
  now require Rust 1.83 or newer.
