import re
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

import render_formula  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]


def release_assets():
    workflow = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
    return re.findall(r"^\s+asset: (\S+)$", workflow, re.MULTILINE)


def checksums_text(assets):
    return "".join(f"{index:064x}  {asset}\n" for index, asset in enumerate(assets, start=1))


class RenderFormulaTests(unittest.TestCase):
    def setUp(self):
        self.template = render_formula.TEMPLATE.read_text(encoding="utf-8")
        self.unix_assets = [a for a in release_assets() if a.endswith(".tar.gz")]

    def test_renders_every_unix_release_asset_with_its_checksum(self):
        sums = render_formula.parse_checksums(checksums_text(release_assets()))
        formula = render_formula.render(self.template, "v1.2.3", sums)
        self.assertNotIn("{{", formula)
        self.assertIn('version "1.2.3"', formula)
        urls = re.findall(r'url "(\S+)"\n\s+sha256 "([0-9a-f]{64})"', formula)
        self.assertEqual(len(urls), len(self.unix_assets))
        for url, digest in urls:
            asset = url.rsplit("/", 1)[1]
            self.assertTrue(url.startswith("https://github.com/prathamekad/codechisel/releases/download/v1.2.3/"))
            self.assertEqual(digest, sums[asset])

    def test_fails_when_a_checksum_is_missing(self):
        sums = render_formula.parse_checksums(checksums_text(self.unix_assets[1:]))
        with self.assertRaisesRegex(ValueError, f"no entry for {re.escape(self.unix_assets[0])}"):
            render_formula.render(self.template, "1.2.3", sums)

    def test_rejects_malformed_versions_and_ignores_malformed_lines(self):
        sums = render_formula.parse_checksums(checksums_text(release_assets()))
        for bad in ["latest", "1.2", '1.2.3" ; system "id', "1.2.3\n", "v1.2.3\n"]:
            with self.subTest(bad), self.assertRaisesRegex(ValueError, "not a release version"):
                render_formula.render(self.template, bad, sums)
        self.assertEqual(render_formula.parse_checksums("abc  x.tar.gz\n"), {})

    def test_cli_writes_the_formula_and_exits_nonzero_on_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            sums = Path(tmp, "SHA256SUMS.txt")
            output = Path(tmp, "codechisel.rb")
            sums.write_text(checksums_text(release_assets()), encoding="utf-8")
            args = ["--version", "v1.0.0", "--checksums", str(sums), "--output", str(output)]
            self.assertEqual(render_formula.main(args), 0)
            self.assertIn("class Codechisel < Formula", output.read_text(encoding="utf-8"))
            sums.write_text("", encoding="utf-8")
            self.assertEqual(render_formula.main(args), 1)


if __name__ == "__main__":
    unittest.main()
