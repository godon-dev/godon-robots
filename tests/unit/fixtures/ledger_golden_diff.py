#!/usr/bin/env python3
"""The golden fixture's proof that only bytes moved: old vs new, values must not stand.

Usage:
    python3 ledger_golden_diff.py OLD NEW
    python3 ledger_golden_diff.py --self-check

Loads two `ledger_golden.json` fixtures. Asserts the same shape — same trial count and
the same number/kind/state/error/value per trial, the same key per ledger_state row —
and for every double-encoded string field (params, attrs, value_json) that parses as
JSON on both sides, compares the PARSED values, not the bytes. Prints two counts:
string fields whose bytes changed, and string fields whose values changed (must be 0).
Exits nonzero if any value changed. --self-check proves the script itself on hand-made
pairs: a bytes-only change passes with values_changed 0, a value change is rejected.
"""
import json
import sys


def _same_exact(rec_a, rec_b, fields, where):
    for f in fields:
        assert rec_a[f] == rec_b[f], f"{where}: {f} changed: {rec_a[f]!r} -> {rec_b[f]!r}"


def _string_field(a, b, where):
    """(bytes_changed, values_changed) for one double-encoded string field pair."""
    bytes_changed = a != b
    try:
        parsed_a, parsed_b = json.loads(a), json.loads(b)
    except (ValueError, TypeError):
        return bytes_changed, bytes_changed
    return bytes_changed, 0 if parsed_a == parsed_b else 1


def compare(old, new):
    assert set(old) == set(new), f"top-level keys differ: {sorted(old)} vs {sorted(new)}"
    bytes_changed = values_changed = 0

    ot, nt = old["trials"], new["trials"]
    assert len(ot) == len(nt), f"trial count changed: {len(ot)} -> {len(nt)}"
    for i, (o, n) in enumerate(zip(ot, nt)):
        _same_exact(o, n, ("number", "kind", "state", "error", "value"), f"trial {i}")
        for f in ("params", "attrs"):
            b, v = _string_field(o[f], n[f], f"trial {i}.{f}")
            bytes_changed += b
            values_changed += v

    ost, nst = old["ledger_state"], new["ledger_state"]
    assert len(ost) == len(nst), f"state row count changed: {len(ost)} -> {len(nst)}"
    for o, n in zip(ost, nst):
        assert o["key"] == n["key"], f"state keys differ: {o['key']!r} vs {n['key']!r}"
        b, v = _string_field(o["value_json"], n["value_json"], f"state {o['key']!r}")
        bytes_changed += b
        values_changed += v

    return bytes_changed, values_changed


def self_check():
    old = {
        "trials": [
            {
                "number": 1,
                "kind": "push",
                "params": "[0.51, 0.49]",
                "value": 0.512,
                "state": "COMPLETE",
                "error": None,
                "attrs": "{\"probe_level\": 75.0}",
            }
        ],
        "ledger_state": [{"key": "k", "value_json": "{\"b\": 2}"}],
    }
    new = {
        "trials": [
            {
                "number": 1,
                "kind": "push",
                "params": "[0.51,0.49]",
                "value": 0.512,
                "state": "COMPLETE",
                "error": None,
                "attrs": "{\"probe_level\":75.0}",
            }
        ],
        "ledger_state": [{"key": "k", "value_json": "{\"b\":2}"}],
    }
    b, v = compare(old, new)
    assert (b, v) == (3, 0), f"bytes-only pair misjudged: ({b}, {v})"

    bad = json.loads(json.dumps(new))
    bad["trials"][0]["params"] = "[0.51,0.50]"
    _, v = compare(old, bad)
    assert v == 1, f"a value change was accepted: values_changed={v}"

    dropped = json.loads(json.dumps(new))
    dropped["ledger_state"] = []
    try:
        compare(old, dropped)
    except AssertionError:
        pass
    else:
        raise SystemExit("self-check failed: a dropped state row was accepted")
    print("self-check ok: bytes-only passes (3, 0); a value change and a dropped row are rejected")


if __name__ == "__main__":
    if "--self-check" in sys.argv[1:]:
        self_check()
        sys.exit(0)
    if len(sys.argv) != 3:
        raise SystemExit("usage: ledger_golden_diff.py OLD NEW | --self-check")
    with open(sys.argv[1]) as f:
        old = json.load(f)
    with open(sys.argv[2]) as f:
        new = json.load(f)
    b, v = compare(old, new)
    print(f"string fields changed bytes: {b}")
    print(f"string fields changed values: {v} (must be 0)")
    if v != 0:
        sys.exit(1)
