#!/usr/bin/env python3
"""Independent offline check for fixtures/search/reference.json (T042).

This mirrors the corpus expectations with Python's own UTF-8/codec/regex
behavior, without importing RustPad. Run from anywhere:

    python3 fixtures/search/check_corpus.py
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).parent
MANIFEST = json.loads((ROOT / "reference.json").read_text(encoding="utf-8"))


def boundaries(text: str):
    result = [0]
    for ch in text:
        result.append(result[-1] + len(ch.encode("utf-8")))
    return result


def fold_scalar(ch: str) -> str:
    lowered = ch.lower()
    return lowered if len(lowered) == 1 else ch


def is_word_char(ch: str) -> bool:
    return ch == "_" or ch.isalnum()


def literal_matches(text: str, query: dict, scope=None):
    needle = query["text"]
    if needle == "":
        return []
    if scope is None:
        try:
            scope = (0, len(text.encode("utf-8")))
        except Exception:
            raise
    data = text.encode("utf-8")
    for offset in scope:
        try:
            data[:offset].decode("utf-8")
            data[offset:].decode("utf-8")
        except UnicodeDecodeError as error:
            raise ValueError("invalid scope") from error
    chars = list(text)
    needle_chars = list(needle)
    offsets = boundaries(text)
    result = []
    index = 0
    case_sensitive = query["case_sensitive"]
    while index + len(needle_chars) <= len(chars):
        start = offsets[index]
        end = offsets[index + len(needle_chars)]
        if start < scope[0]:
            index += 1
            continue
        if end > scope[1]:
            break
        if case_sensitive:
            equal = chars[index : index + len(needle_chars)] == needle_chars
        else:
            equal = all(
                fold_scalar(a) == fold_scalar(b)
                for a, b in zip(chars[index : index + len(needle_chars)], needle_chars)
            )
        if equal and query.get("whole_word", False):
            before = chars[index - 1] if index > 0 else None
            after_index = index + len(needle_chars)
            after = chars[after_index] if after_index < len(chars) else None
            if (before is not None and is_word_char(before)) or (
                after is not None and is_word_char(after)
            ):
                equal = False
        if equal:
            result.append([start, end])
            index += len(needle_chars)
        else:
            index += 1
    return result


def regex_compile(query: dict):
    pattern = query["text"].replace(r"\p{L}", r"[^\W\d_]")
    flags = 0
    if query.get("multiline", False):
        flags |= re.MULTILINE
    if not query.get("case_sensitive", True):
        flags |= re.IGNORECASE
    return re.compile(pattern, flags)


def regex_matches(text: str, query: dict, scope=None):
    if scope is None:
        scope = (0, len(text.encode("utf-8")))
    compiled = regex_compile(query)
    offsets = boundaries(text)
    result = []
    for match in compiled.finditer(text):
        group_ranges = []
        spans = [match.span(0)]
        for group_index in range(1, (compiled.groups or 0) + 1):
            spans.append(match.span(group_index))
        for span in spans:
            if span == (-1, -1):
                group_ranges.append(None)
            else:
                group_ranges.append(
                    [offsets[span[0]], offsets[span[1]]]
                )
        full = group_ranges[0]
        if full[0] < scope[0] or full[1] > scope[1]:
            continue
        result.append(
            {
                "range": full,
                "groups": group_ranges,
                "names": dict(compiled.groupindex),
            }
        )
    return result


def expect_error(name: str, statement):
    try:
        statement()
    except Exception:
        return
    raise AssertionError(f"{name}: expected failure but succeeded")


def check_literal():
    for case in MANIFEST["literal"]:
        text = case["text"]
        query = case["query"]
        scope = tuple(case["scope"])
        actual = literal_matches(text, query, scope)
        assert actual == case["expected_matches"], (case["id"], actual)
        assert len(actual) == case["expected_count"], case["id"]
        assert scope == (0, len(text.encode("utf-8"))), case["id"]
        for previous, current in zip(actual, actual[1:]):
            assert previous[1] <= current[0], case["id"]


def check_regex():
    for case in MANIFEST["regex"]:
        text = case["text"]
        query = case["query"]
        if "expected_error" in case:
            expect_error(case["id"], lambda: regex_compile(query))
            continue
        actual = regex_matches(text, query, tuple(case["scope"]))
        assert len(actual) == case["expected_count"], case["id"]
        assert actual == case["expected_matches"], (case["id"], actual)
        if "replacement" in case:
            compiled = regex_compile(query)
            first = compiled.search(text)
            replacement = re.sub(
                r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}",
                lambda found: "\\g<" + found.group(1) + ">",
                case["replacement"],
            )
            assert first.expand(replacement) == case["expected_expansion"], case["id"]


def check_selection():
    for case in MANIFEST["selection"]:
        text = case["text"]
        query = case["query"]
        selection = tuple(case["selection"])
        if case["kind"] == "literal":
            document = literal_matches(text, query)
            if "expected_error" in case:
                expect_error(
                    case["id"], lambda: literal_matches(text, query, selection)
                )
            else:
                selected = literal_matches(text, query, selection)
        else:
            document = regex_matches(text, query)
            for entry in document:
                entry["names"] = dict(entry["names"])
            if "expected_error" in case:
                expect_error(
                    case["id"], lambda: regex_matches(text, query, selection)
                )
            else:
                selected = regex_matches(text, query, selection)
        assert len(document) == case["expected_document_count"], case["id"]
        assert document == case["expected_document_matches"], (case["id"], document)
        if "expected_error" in case:
            continue
        assert len(selected) == case["expected_selection_count"], case["id"]
        assert selected == case["expected_selection_matches"], (case["id"], selected)


def encode_directory_file(entry: dict) -> bytes:
    if "hex" in entry:
        return bytes.fromhex(entry["hex"])
    content = entry["content"]
    encoding = entry["encoding"]
    if encoding == "utf-8":
        return content.encode("utf-8")
    if encoding == "utf-16le-bom":
        return b"\xff\xfe" + content.encode("utf-16-le")
    raise AssertionError(f"unknown encoding {encoding}")


def check_directory():
    directory = MANIFEST["directory"]
    query = directory["query"]
    searched = 0
    files_with_hits = 0
    skipped_binary = 0
    skipped_invalid = 0
    total = 0
    for entry in directory["files"]:
        raw = encode_directory_file(entry)
        status = entry["status"]
        if status == "text":
            if entry["encoding"] == "utf-16le-bom":
                text = raw[2:].decode("utf-16-le")
            else:
                text = raw.decode("utf-8")
            assert text == entry["content"], entry["path"]
            actual = literal_matches(text, query)
            assert len(actual) == entry["expected_count"], entry["path"]
            assert actual == entry["expected_matches"], (entry["path"], actual)
            searched += 1
            total += len(actual)
            if actual:
                files_with_hits += 1
        elif status == "skipped_binary":
            expect_error(entry["path"], lambda: raw.decode("utf-8"))
            skipped_binary += 1
        elif status == "skipped_invalid_encoding":
            assert raw.startswith(b"\xff\xfe")
            expect_error(entry["path"], lambda: raw.decode("utf-16"))
            skipped_invalid += 1
        else:
            raise AssertionError(status)
        assert entry["expected_matches"] == [] or status == "text"
    assert searched == directory["expected_searched_files"]
    assert files_with_hits == directory["expected_files_with_matches"]
    assert skipped_binary == directory["expected_skipped_binary"]
    assert skipped_invalid == directory["expected_skipped_invalid_encoding"]
    assert total == directory["expected_total_matches"]
    assert directory["symlinks"]


def check_open_tabs():
    section = MANIFEST["open_tabs"]
    query = section["query"]
    labels = []
    identities = set()
    total = 0
    with_hits = 0
    for tab in section["tabs"]:
        labels.append(tab["label"])
        identity = (tab["document"], tab["revision"])
        assert identity not in identities
        identities.add(identity)
        actual = literal_matches(tab["text"], query)
        assert len(actual) == tab["expected_count"], tab["label"]
        assert actual == tab["expected_matches"], (tab["label"], actual)
        total += len(actual)
        if actual:
            with_hits += 1
    assert len(labels) != len(set(labels)), "labels should intentionally repeat"
    assert total == section["expected_total_matches"]
    assert with_hits == section["expected_documents_with_hits"]


def check_changed_file():
    section = MANIFEST["changed_file"]
    query = section["query"]
    file_case = section["file"]
    before_text = file_case["before"]["content"]
    after_text = file_case["after"]["content"]
    before = literal_matches(before_text, query)
    after = literal_matches(after_text, query)
    assert before == file_case["before"]["expected_matches"]
    assert after == file_case["after"]["expected_matches"]
    assert len(before) == file_case["before"]["expected_count"]
    assert len(after) == file_case["after"]["expected_count"]
    assert before != after
    old_start, old_end = before[1]
    assert after_text.encode("utf-8")[old_start:old_end].decode("utf-8") == file_case[
        "old_second_range_now"
    ]
    tab_case = section["open_tab"]
    assert literal_matches(tab_case["before"]["text"], query) == tab_case["before"][
        "expected_matches"
    ]
    assert literal_matches(tab_case["after"]["text"], query) == tab_case["after"][
        "expected_matches"
    ]
    assert tab_case["before"]["revision"] != tab_case["after"]["revision"]


def stress_text(spec: dict, folder: int, file_index: int) -> bytes:
    lines = [f"folder={folder:02d} file={file_index:02d}\n"]
    for line in range(spec["lines_per_file"]):
        lines.append(
            f"row={line:02d} folder={folder:02d} file={file_index:02d} token=needle\n"
        )
    return "".join(lines).encode("utf-8")


def check_stress_spec():
    spec = MANIFEST["stress_generator"]
    text_files = spec["folders"] * spec["files_per_folder"]
    matches = text_files * spec["lines_per_file"]
    assert text_files == spec["expected_text_files"]
    assert matches == spec["expected_matches"]
    assert spec["folders"] * spec["binary_files_per_folder"] == spec[
        "expected_binary_files"
    ]
    assert spec["folders"] * spec["empty_files_per_folder"] == spec[
        "expected_empty_files"
    ]
    assert spec["expected_text_files"] + spec["expected_binary_files"] + spec[
        "expected_empty_files"
    ] == spec["expected_regular_files"]
    sample = stress_text(spec, spec["folders"] - 1, spec["files_per_folder"] - 1)
    assert len(sample) == spec["expected_file_length"]
    positions = [
        [match.start(), match.end()]
        for match in re.finditer(re.escape(spec["query"]["text"]), sample.decode("utf-8"))
    ]
    assert len(positions) == spec["lines_per_file"]
    assert positions[0] == spec["expected_first_match"]
    assert positions[-1] == spec["expected_last_match"]


def main() -> int:
    check_literal()
    check_regex()
    check_selection()
    check_directory()
    check_open_tabs()
    check_changed_file()
    check_stress_spec()
    print("fixtures/search/reference.json: all checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
