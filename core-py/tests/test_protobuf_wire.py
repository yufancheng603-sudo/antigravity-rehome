"""Unit tests for PathRewriter, exclusions, and lossless Protobuf wire-format rewriter."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from antigravity_rehome.paths import PathRewriter, local_path_to_uri, uri_to_local_path
from antigravity_rehome.protobuf_wire import (
    WireField,
    encode_agyhub_entry,
    encode_wire_fields,
    merge_agyhub_summaries,
    parse_agyhub_summaries,
    parse_wire_fields,
    rewrite_proto_bytes,
)


class TestPathAndUriConversion(unittest.TestCase):
    def test_windows_uri_roundtrip_with_spaces_and_cjk(self) -> None:
        win_path = r"d:\Work\Demo\中文示例"
        uri = local_path_to_uri(win_path, "windows", encode_colon=True)
        self.assertEqual(uri, "file:///d%3A/Work/Demo/%E4%B8%AD%E6%96%87%E7%A4%BA%E4%BE%8B")
        self.assertEqual(uri_to_local_path(uri), win_path)

        space_path = r"d:\Work\Demo\My App"
        space_uri = local_path_to_uri(space_path, "windows", encode_colon=True)
        self.assertEqual(space_uri, "file:///d%3A/Work/Demo/My%20App")
        self.assertEqual(uri_to_local_path(space_uri), space_path)

    def test_macos_uri_roundtrip(self) -> None:
        mac_path = "/Users/alice/Projects/My App"
        uri = local_path_to_uri(mac_path, "macos", encode_colon=True)
        self.assertEqual(uri, "file:///Users/alice/Projects/My%20App")
        self.assertEqual(uri_to_local_path(uri), mac_path)

    def test_boundary_safe_rewriting_win_to_mac(self) -> None:
        rw = PathRewriter(
            [
                (r"d:\Work\Demo\My App", "/Users/alice/Work/My App"),
                (r"C:\Users\Alice\.gemini", "/Users/alice/.gemini"),
            ],
            target_os="macos",
        )
        # Should rewrite exact path & subpath, NOT sibling prefix "My App 2"
        self.assertEqual(
            rw.rewrite_text("file:///d%3A/Work/Demo/My%20App"),
            "file:///Users/alice/Work/My%20App",
        )
        self.assertEqual(
            rw.rewrite_text("file:///d:/Work/Demo/My%20App/src/app.py"),
            "file:///Users/alice/Work/My%20App/src/app.py",
        )
        self.assertEqual(
            rw.rewrite_text(r"d:\Work\Demo\My App\src\app.py"),
            "/Users/alice/Work/My App/src/app.py",
        )
        self.assertEqual(
            rw.rewrite_text("file:///d%3A/Work/Demo/My%20App%202"),
            "file:///d%3A/Work/Demo/My%20App%202",
        )
        self.assertEqual(
            rw.rewrite_text(r"C:\Users\Alice\.gemini\config\plugins\demo\run.py"),
            "/Users/alice/.gemini/config/plugins/demo/run.py",
        )


class TestProtobufWireRewriter(unittest.TestCase):
    def test_nested_ascii_length_prefix_edge_case(self) -> None:
        """Critical edge case: f1 len=35 starts with 0x0a 0x23 ('\\n#') which is printable UTF-8!"""
        inner_str = b"file:///d:/Work/Demo/My%20App/foo00"
        self.assertEqual(len(inner_str), 35)  # 0x23 == '#'
        nested = encode_wire_fields([WireField(1, 2, inner_str)])
        # Verify nested message happens to be valid printable UTF-8!
        self.assertEqual(nested.decode("utf-8"), "\n#file:///d:/Work/Demo/My%20App/foo00")

        outer = encode_wire_fields(
            [
                WireField(1, 2, nested),
                WireField(2, 0, b"\x2a"),  # varint 42
            ]
        )
        rw = PathRewriter([(r"d:\Work\Demo\My App", "/Users/alice/NewLocation/My App")], target_os="macos")
        rewritten, changed = rewrite_proto_bytes(outer, rw)
        self.assertTrue(changed)

        # Must still decode cleanly as nested message with updated BOTH inner and outer lengths!
        outer_fields = parse_wire_fields(rewritten)
        assert outer_fields is not None
        self.assertEqual(len(outer_fields), 2)
        inner_fields = parse_wire_fields(outer_fields[0].raw_value)
        assert inner_fields is not None
        self.assertEqual(len(inner_fields), 1)
        self.assertEqual(
            inner_fields[0].raw_value.decode("utf-8"),
            "file:///Users/alice/NewLocation/My%20App/foo00",
        )

    def test_opaque_binary_blob_preserved_verbatim(self) -> None:
        """Mirrors Antigravity trajectory_metadata_blob.f15 opaque binary bytes (invalid wire types)."""
        opaque = bytes([0xFE, 0xFF, 0x06, 0x07, 0x00, 0x80, 0x81, 0x99]) * 20
        msg = encode_wire_fields(
            [
                WireField(1, 2, encode_wire_fields([WireField(1, 2, b"file:///d:/Work/Demo/My%20App")])),
                WireField(7, 2, b"file:///d%3A/Work/Demo/My%20App"),
                WireField(15, 2, opaque),
                WireField(18, 2, b"4106344c-d1e8-4761-b293-105dbb465e71"),
            ]
        )
        rw = PathRewriter([(r"d:\Work\Demo\My App", r"E:\NewWork\My App")], target_os="windows")
        out, changed = rewrite_proto_bytes(msg, rw)
        self.assertTrue(changed)
        fields = parse_wire_fields(out)
        assert fields is not None
        self.assertEqual(len(fields), 4)
        self.assertEqual(fields[2].field_num, 15)
        self.assertEqual(fields[2].raw_value, opaque)
        self.assertEqual(fields[1].raw_value, b"file:///e%3A/NewWork/My%20App")
        nested = parse_wire_fields(fields[0].raw_value)
        assert nested is not None
        self.assertEqual(nested[0].raw_value, b"file:///e:/NewWork/My%20App")

    def test_agyhub_summaries_merge_preserves_existing_entries(self) -> None:
        existing_a = encode_wire_fields([WireField(1, 2, b"Existing Title A")])
        existing_b = encode_wire_fields([WireField(1, 2, b"Old Title B")])
        existing_pb = encode_wire_fields(
            [
                encode_agyhub_entry("aaaa-1111", existing_a),
                encode_agyhub_entry("bbbb-2222", existing_b),
            ]
        )
        new_b = encode_wire_fields([WireField(1, 2, b"Updated Title B")])
        new_c = encode_wire_fields([WireField(1, 2, b"Brand New Title C")])
        merged = merge_agyhub_summaries(existing_pb, {"bbbb-2222": new_b, "cccc-3333": new_c})

        parsed = dict(parse_agyhub_summaries(merged))
        self.assertEqual(set(parsed.keys()), {"aaaa-1111", "bbbb-2222", "cccc-3333"})
        self.assertEqual(parsed["aaaa-1111"], existing_a)
        self.assertEqual(parsed["bbbb-2222"], new_b)
        self.assertEqual(parsed["cccc-3333"], new_c)


if __name__ == "__main__":
    unittest.main()
