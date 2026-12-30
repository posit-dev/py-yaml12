from __future__ import annotations

import datetime as dt
from pathlib import Path

import pytest

import yaml12


class CustomError(Exception):
    pass


def _apply_tag_handlers(obj: object, handlers: dict[str, object]):
    """Walk a parsed YAML tree and invoke handlers for tagged Yaml nodes."""
    if isinstance(obj, yaml12.Yaml):
        inner = _apply_tag_handlers(obj.value, handlers)
        tagged = yaml12.Yaml(inner, obj.tag)
        handler = handlers.get(obj.tag)
        return handler(tagged) if handler else tagged
    if isinstance(obj, list):
        return [_apply_tag_handlers(item, handlers) for item in obj]
    if isinstance(obj, dict):
        return {
            _apply_tag_handlers(k, handlers): _apply_tag_handlers(v, handlers)
            for k, v in obj.items()
        }
    return obj


def _assert_no_tagged(obj: object):
    if isinstance(obj, yaml12.Yaml):
        raise AssertionError(f"unexpected Yaml value: {obj}")
    if isinstance(obj, list):
        for item in obj:
            _assert_no_tagged(item)
    if isinstance(obj, dict):
        for k, v in obj.items():
            _assert_no_tagged(k)
            _assert_no_tagged(v)


def test_tag_handlers_transform_values_to_domain_types():
    text = """\
workdir: !path /srv/app
schedule:
  - !seconds 1.5
  - wait
  - !seconds 0.25
started_at: !ts 2024-11-22T18:30:00Z
"""
    handlers = {
        "!path": Path,
        "!seconds": lambda value: dt.timedelta(seconds=float(value)),
        "!ts": lambda value: dt.datetime.fromisoformat(
            str(value).replace("Z", "+00:00")
        ),
    }

    converted = yaml12.parse_yaml(text, handlers=handlers)

    _assert_no_tagged(converted)
    assert converted["workdir"] == Path("/srv/app")
    assert converted["schedule"][0] == dt.timedelta(seconds=1.5)
    assert converted["schedule"][1] == "wait"
    assert converted["schedule"][2] == dt.timedelta(seconds=0.25)
    assert converted["started_at"] == dt.datetime(
        2024, 11, 22, 18, 30, tzinfo=dt.timezone.utc
    )


def test_tag_handlers_update_keys_and_nested_structures():
    env = {"HOME": "/home/example", "CONF": "/etc/app.conf"}
    text = """\
? !env HOME
: {cfg: !env CONF}
paths:
  !path /tmp/output: done
"""
    handlers = {
        "!env": env.__getitem__,
        "!path": Path,
    }

    converted = yaml12.parse_yaml(text, handlers=handlers)

    _assert_no_tagged(converted)
    assert converted[env["HOME"]] == {"cfg": env["CONF"]}
    assert converted["paths"][Path("/tmp/output")] == "done"


def test_read_yaml_applies_handlers(tmp_path):
    path = tmp_path / "handler.yml"
    path.write_text("value: !upper foo", encoding="utf-8")
    handlers = {"!upper": lambda value: str(value).upper()}

    parsed = yaml12.read_yaml(str(path), handlers=handlers)

    _assert_no_tagged(parsed)
    assert parsed == {"value": "FOO"}


def test_manual_postprocessing_of_tagged_values_and_keys():
    env = {"HOME": "/home/example", "CONF": "/etc/app.conf"}
    text = """\
workdir: !path /srv/app
paths:
  !path /tmp/output: done
config:
  - !seconds 1.5
  - wait
  - !seconds 0.25
start_at: !ts 2024-11-22T18:30:00Z
? !env HOME
: !env CONF
"""
    raw = yaml12.parse_yaml(text)
    assert isinstance(raw["workdir"], yaml12.Yaml)
    assert any(isinstance(k, yaml12.Yaml) for k in raw["paths"].keys())
    assert isinstance(raw["config"][0], yaml12.Yaml)

    handlers = {
        "!path": lambda tagged: Path(tagged.value),
        "!seconds": lambda tagged: dt.timedelta(seconds=float(tagged.value)),
        "!ts": lambda tagged: dt.datetime.fromisoformat(
            str(tagged.value).replace("Z", "+00:00")
        ),
        "!env": lambda tagged: env[tagged.value],
    }

    converted = _apply_tag_handlers(raw, handlers)

    _assert_no_tagged(converted)
    assert converted["workdir"] == Path("/srv/app")
    assert converted["paths"][Path("/tmp/output")] == "done"
    assert converted["config"][0] == dt.timedelta(seconds=1.5)
    assert converted["config"][1] == "wait"
    assert converted["config"][2] == dt.timedelta(seconds=0.25)
    assert converted["start_at"] == dt.datetime(
        2024, 11, 22, 18, 30, tzinfo=dt.timezone.utc
    )
    assert converted[env["HOME"]] == env["CONF"]


def test_handler_exception_passes_through_for_value():
    def blow_up(tagged):
        raise CustomError("boom value")

    with pytest.raises(CustomError, match="boom value"):
        yaml12.parse_yaml("value: !boom 1", handlers={"!boom": blow_up})


def test_handler_exception_passes_through_for_key():
    def blow_up(tagged):
        raise CustomError("boom key")

    text = """\
? !boom key
: value
"""
    with pytest.raises(CustomError, match="boom key"):
        yaml12.parse_yaml(text, handlers={"!boom": blow_up})


def test_handlers_receive_plain_python_types():
    captured: dict[str, tuple[type[object], object]] = {}

    def remember(name: str):
        def handler(value: object):
            captured[name] = (type(value), value)
            return value if name != "key" else f"handled:{value}"

        return handler

    handlers = {
        "!s": remember("scalar"),
        "!seq": remember("seq"),
        "!m": remember("map"),
        "!key": remember("key"),
    }

    text = """\
scalar: !s value
seq: !seq [1, 2]
map: !m {a: 1, b: 2}
? !key raw
: val
"""

    parsed = yaml12.parse_yaml(text, handlers=handlers)

    assert captured["scalar"][0] is str and captured["scalar"][1] == "value"
    assert captured["seq"][0] is list and captured["seq"][1] == [1, 2]
    assert captured["map"][0] is dict and captured["map"][1] == {"a": 1, "b": 2}
    assert captured["key"][0] is str and captured["key"][1] == "raw"
    assert parsed == {
        "scalar": "value",
        "seq": [1, 2],
        "map": {"a": 1, "b": 2},
        "handled:raw": "val",
    }


def test_handlers_match_verbatim_and_expanded_tag_uris():
    text = """\
%TAG !e! tag:example.com,2024:widgets/
---
verbatim: !<gizmo> foo
expanded: !e!gizmo bar
"""

    handlers = {
        "gizmo": lambda value: f"verbatim:{value}",
        "tag:example.com,2024:widgets/gizmo": lambda value: f"expanded:{value}",
    }

    assert yaml12.parse_yaml(text, handlers=handlers) == {
        "verbatim": "verbatim:foo",
        "expanded": "expanded:bar",
    }


def test_handlers_accept_core_shorthand_keys():
    assert (
        yaml12.parse_yaml(
            "!!timestamp 2025-01-01",
            handlers={"!!timestamp": lambda value: f"ts:{value}"},
        )
        == "ts:2025-01-01"
    )


def test_scalar_handlers_receive_decoded_text() -> None:
    handlers = {
        "!!int": lambda s: f"i{s}",
        "!!float": str,
        "!!bool": str,
        "!!null": str,
        "!!str": str.upper,
        "int": str,
    }
    chunks = [
        r'key: [+0016, !!int "\x31',
        r'\x36", 1.20, True, ~, "16", ! true, !<int> abc]',
        "\nempty:",
    ]
    assert yaml12.parse_yaml(chunks, handlers=handlers) == {
        "KEY": ["i+0016", "i16", "1.20", "True", "~", "16", "TRUE", "abc"],
        "EMPTY": "",
    }
    assert yaml12.parse_yaml("!!int abc", handlers=handlers) == "iabc"
    assert yaml12.parse_yaml("!<!!int> 16", handlers=handlers) == yaml12.Yaml(
        "16", "!<!!int>"
    )
    with pytest.raises(ValueError, match="!!int.*sequence"):
        yaml12.parse_yaml("!!int [1]", handlers=handlers)


def test_read_yaml_can_preserve_large_integer_keys_and_aliases(tmp_path: Path) -> None:
    path = tmp_path / "ids.yaml"
    identifier = "170141183460469231731687303715884105727"
    keys = ["9223372036854775808", "9223372036854775809"]
    path.write_text(
        f"{keys[0]}: &id !!int {identifier}\n{keys[1]}: *id", encoding="utf-8"
    )
    assert yaml12.read_yaml(path, handlers={"!!int": str}) == dict.fromkeys(
        keys, identifier
    )


def test_only_int_handlers_extend_integer_range() -> None:
    text = "[9223372036854775808, 0xffffffffffffffff, 0o20, -42, 0x-1]"
    assert yaml12.parse_yaml(text, handlers={"!!int": str}) == [
        "9223372036854775808",
        "0xffffffffffffffff",
        "0o20",
        "-42",
        "0x-1",
    ]
    handlers = {"tag:yaml.org,2002:float": str, "tag:yaml.org,2002:str": str.upper}
    assert yaml12.parse_yaml(text, handlers=handlers) == [
        "9223372036854775808",
        "0XFFFFFFFFFFFFFFFF",
        16,
        -42,
        "0X-1",
    ]


def test_handled_keys_compare_by_tag_and_text_before_callbacks() -> None:
    with pytest.raises(ValueError, match="duplicated key in mapping"):
        yaml12.parse_yaml('16: a\n!!int "16": b', handlers={"!!int": pytest.fail})
    handlers = {"tag:yaml.org,2002:int": str}
    assert yaml12.parse_yaml("16: a\n0x10: b", handlers=handlers) == {
        "16": "a",
        "0x10": "b",
    }
    with pytest.raises(ValueError, match="duplicate.*Python"):
        yaml12.parse_yaml('16: a\n"16": b', handlers=handlers)


def test_scalar_handlers_match_resolved_tags() -> None:
    text = "%TAG !y! tag:yaml.org,2002:\n---\n[!y!int 012, ! a, !custom 1]"
    handlers = {"!!int": str, "!!str": pytest.fail, "!": str.upper, "!custom": int}
    assert yaml12.parse_yaml(text, handlers=handlers) == ["012", "A", 1]
    with pytest.raises(ValueError, match="duplicate handler"):
        yaml12.parse_yaml("1", handlers={"tag:yaml.org,2002:int": str, "!!int": int})


def test_handlers_match_resolved_names() -> None:
    text = "[!gizmo a, !<gizmo> b, !!set {x}, !<tag:yaml.org,2002:set> {y}]"
    handlers = {"!gizmo": str.upper, "gizmo": str, "tag:yaml.org,2002:set": list}
    assert yaml12.parse_yaml(text, handlers=handlers) == ["A", "b", ["x"], ["y"]]
    encoded = yaml12.format_yaml(yaml12.parse_yaml(text))
    assert yaml12.parse_yaml(encoded, handlers=handlers) == ["A", "b", ["x"], ["y"]]


def test_verbatim_handler_key_decodes_escapes_once() -> None:
    text = "[!<foo%20bar> a, !<foo%2520bar> b]"
    first, second = yaml12.parse_yaml(text)
    handlers = {first.tag: str.upper, "foo%20bar": str}
    assert yaml12.parse_yaml(text, handlers=handlers) == ["A", "b"]
    with pytest.raises(ValueError, match="duplicate handler"):
        yaml12.parse_yaml(text, handlers={second.tag: str, "foo%20bar": str})


def test_utf8_escapes_in_tag_prefix_and_suffix() -> None:
    text = "%TAG !e! tag:example.com,2026:caf%C3%A9/\n---\n!e!%E2%82%AC%F0%9F%94%91 value"
    handlers = {"tag:example.com,2026:café/€🔑": str.upper}
    assert yaml12.parse_yaml(text, handlers=handlers) == "VALUE"
    tagged = yaml12.parse_yaml(text)
    assert tagged.tag == "!<tag:example.com,2026:caf%C3%A9/%E2%82%AC%F0%9F%94%91>"
    assert yaml12.parse_yaml(yaml12.format_yaml(tagged)) == tagged


def test_tagged_scalar_preserves_string_value():
    out = yaml12.parse_yaml("!foo 001")

    assert isinstance(out, yaml12.Yaml)
    assert out.tag == "!foo"
    assert out.value == "001"
    assert isinstance(out.value, str)


def test_non_specific_tag_requests_default_node_type() -> None:
    assert yaml12.parse_yaml("! [! 001, ! {x: 1}]") == ["001", {"x": 1}]


def test_non_specific_tag_scalar_with_handler_overrides_value():
    calls = []

    def handle_non_specific(value):
        calls.append(value)
        return f"handled:{value}"

    out = yaml12.parse_yaml("! 001", handlers={"!": handle_non_specific})

    assert out == "handled:001"
    assert calls == ["001"]
    assert isinstance(calls[0], str)


def test_non_specific_handler_used_with_large_registry():
    calls = []
    handlers = {
        f"!h{idx}": (lambda value, idx=idx: f"{idx}:{value}") for idx in range(1, 9)
    }
    handlers["!"] = lambda value: calls.append(value) or f"non-specific:{value}"

    out = yaml12.parse_yaml("! 42", handlers=handlers)

    assert out == "non-specific:42"
    assert calls == ["42"]
