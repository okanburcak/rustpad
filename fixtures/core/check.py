"""Offline consistency checks for the fixture data, independent of RustPad."""
import json
import unittest
from pathlib import Path
from xml.parsers import expat

ROOT = Path(__file__).parent
CASES = json.loads((ROOT / "index.json").read_bytes())["fixtures"]


class Fixtures(unittest.TestCase):
    def test_t006_bytes_and_results(self):
        self.assertEqual(len(CASES), len({case["id"] for case in CASES}))
        for case in CASES:
            with self.subTest(case=case["id"]):
                source = case["input_bytes"]
                raw = (ROOT / case["path"]).read_bytes()
                self.assertEqual(raw, source.encode(case["encoding"]))
                self.assertTrue(case["preservation_checks"])
                result = case["expected"]
                output = result["output"]
                if output == "same_as_input":
                    output = source
                if "error" in result:
                    self.assertEqual(source, output)
                for token in result.get("highlighting", {}):
                    self.assertIn(token, source)
                if "selection" in case:
                    start, end = case["selection"]
                    self.assertLess(start, end)
                    prefix = raw[:start].decode()
                    suffix = raw[end:].decode()
                    self.assertTrue(output.startswith(prefix))
                    self.assertTrue(output.endswith(suffix))
                    with self.assertRaises(json.JSONDecodeError):
                        json.loads(source)
                    source = raw[start:end].decode()
                    output = output[len(prefix):len(output)-len(suffix)]
                else:
                    prefix = ""
                if case["language"] == "json":
                    if "error" in result:
                        with self.assertRaises(json.JSONDecodeError) as caught:
                            json.loads(source)
                        before = prefix + source[:caught.exception.pos]
                        self.assertEqual(result["error"], {
                            "line": before.count("\n") + 1,
                            "column": len(before.rsplit("\n", 1)[-1]) + 1,
                        })
                    else:
                        self.assertEqual(json.loads(source.removeprefix("\ufeff")),
                                         json.loads(output.removeprefix("\ufeff")))
                elif case["language"] == "xml":
                    if "error" in result:
                        with self.assertRaises(expat.ExpatError) as caught:
                            expat.ParserCreate().Parse(source, True)
                        error = caught.exception
                        # Expat points to the name after the closing tag opener.
                        self.assertEqual(result["error"], {
                            "line": error.lineno, "column": error.offset - 1,
                        })
                    else:
                        expat.ParserCreate().Parse(source, True)
                        expat.ParserCreate().Parse(output, True)


if __name__ == "__main__":
    unittest.main()
