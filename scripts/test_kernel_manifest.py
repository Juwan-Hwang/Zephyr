"""Offline release pipeline checks. Run with python -m unittest discover -s scripts."""

import gzip
import hashlib
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

import kernel_manifest as pins


def release_for(entry, tag):
    assets = []
    for asset in entry['assets'].values():
        name = asset['name'].format(ver=tag)
        assets.append(dict(name=name, digest='sha256:' + asset['sha256'], size=asset['size'],
                           browser_download_url=pins.release_url(entry['repo'], tag, name)))
    return dict(tag_name=tag, draft=False, prerelease=False, assets=assets)


class ManifestTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.output = self.root / 'program'

    def test_pins_round_trip_and_reject_missing_digest(self):
        content = pins.MANIFEST.read_text(encoding='utf-8')
        entry = tomllib.loads(content)['mihomo']
        tag = entry['version']
        release = release_for(entry, tag)
        digests = {a["sha256"]: next(iter(a["files"].values())) for a in entry["assets"].values()}
        with patch.object(pins, "binary_digest", side_effect=lambda url, a, member: digests[a["digest"][7:]]):
            self.assertEqual(pins.updated_manifest(tag, release), content)
        with patch.dict(release['assets'][0], browser_download_url='https://example.invalid/other'):
            with self.assertRaisesRegex(ValueError, 'invalid release metadata'):
                pins.updated_manifest(tag, release)
        release['assets'][0]['digest'] = None
        with self.assertRaises(ValueError):
            pins.updated_manifest(tag, release)

    def test_executable_pin_requires_verified_archive(self):
        payload = b"executable"
        data = gzip.compress(payload)
        asset = dict(size=len(data), digest="sha256:" + hashlib.sha256(data).hexdigest())
        with patch.object(pins, "download", side_effect=lambda _, dest: dest.write_bytes(data)):
            self.assertEqual(pins.binary_digest("unused", asset, None), hashlib.sha256(payload).hexdigest())
            asset["digest"] = "sha256:" + "0" * 64
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                pins.binary_digest("unused", asset, None)

    @patch.object(pins, "binary_digest", return_value="1" * 64)
    def test_mihomo_refresh_preserves_extension_pins(self, _digest):
        content = pins.MANIFEST.read_text(encoding='utf-8')
        original = tomllib.loads(content)
        tag = 'v99.10.1'
        release = release_for(original.pop('mihomo'), tag)
        manifest = self.root / 'kernels.toml'
        with patch.object(pins, 'MANIFEST', manifest):
            for header in ['[sing-box]  # stable', "['sing-box']", '[ sing-box ]']:
                with self.subTest(header=header):
                    variant = content.replace('["sing-box"]', header, 1)
                    self.assertNotEqual(variant, content)
                    self.assertEqual(tomllib.loads(variant), tomllib.loads(content))
                    manifest.write_text(variant, encoding='utf-8')
                    updated = pins.updated_manifest(tag, release)
                    self.assertEqual(updated.partition(pins.MIHOMO_END)[2],
                                     variant.partition(pins.MIHOMO_END)[2])
                    refreshed = tomllib.loads(updated)
                    self.assertEqual(refreshed.pop('mihomo')['version'], tag)
                    self.assertEqual(refreshed, original)

            misplaced = content.replace(pins.MIHOMO_END, '') + '\n' + pins.MIHOMO_END
            manifest.write_text(misplaced, encoding='utf-8')
            with self.assertRaisesRegex(ValueError, 'other kernel pins'):
                pins.updated_manifest(tag, release)

    def test_host_extension_verifies_before_replacing_archive(self):
        asset = tomllib.loads(pins.MANIFEST.read_text())["sing-box"]["assets"]["linux-aarch64"]
        path = self.root / asset["name"].format(ver="1.14.10")
        path.write_bytes(b"previous")
        with patch.object(pins.host, "system", return_value="Linux"), \
                patch.object(pins.host, "machine", return_value="arm64"), \
                patch.object(pins, "download", side_effect=lambda _, dest: dest.write_bytes(b"bad")) as fetch:
            with self.assertRaisesRegex(ValueError, "size mismatch"):
                pins.fetch_host_archive(self.root, "sing-box")
            self.assertEqual(fetch.call_args.args[0],
                             f"https://github.com/SagerNet/sing-box/releases/download/v1.14.10/{path.name}")
        self.assertEqual(path.read_bytes(), b"previous")

    def test_host_mihomo_checks_archive_before_publication(self):
        entry = tomllib.loads(pins.MANIFEST.read_text())["mihomo"]
        name = entry["assets"]["linux-x86_64"]["name"].format(ver=entry["version"])
        with patch.object(pins.host, "system", return_value="Linux"), \
                patch.object(pins.host, "machine", return_value="x86_64"), \
                patch.object(pins, "download", side_effect=lambda _, dest: dest.write_bytes(b"bad")) as fetch:
            with self.assertRaisesRegex(ValueError, "size mismatch"):
                pins.fetch_host_archive(self.root, "mihomo")
            self.assertEqual(fetch.call_args.args[0], pins.release_url(pins.REPO, entry['version'], name))
        self.assertFalse((self.root / name).exists())

    def test_reject_before_unpack(self):
        archive = self.root / 'artifact.gz'
        data = gzip.compress(b'kernel')
        archive.write_bytes(data)
        asset = dict(size=len(data), sha256=hashlib.sha256(data).hexdigest())
        for invalid in [dict(asset, size=0), dict(asset, size=len(data)+1), dict(asset, sha256='0'*64)]:
            with self.assertRaises(ValueError):
                pins.unpack(archive, invalid, self.output)
            self.assertFalse(self.output.exists())
        pins.unpack(archive, asset, self.output)
        self.assertEqual(self.output.read_bytes(), b'kernel')

    def test_zip_must_contain_only_the_planned_member(self):
        archive = self.root / 'artifact.zip'
        for entries in [['other.exe'], ['../kernel.exe'], ['kernel.exe', 'extra.dll'], ['kernel.exe']]:
            with zipfile.ZipFile(archive, 'w') as package:
                for member in entries:
                    package.writestr(member, b'kernel')
            data = archive.read_bytes()
            asset = dict(size=len(data), sha256=hashlib.sha256(data).hexdigest(), member='kernel.exe')
            if entries == ['kernel.exe']:
                pins.unpack(archive, asset, self.output)
                self.assertEqual(self.output.read_bytes(), b'kernel')
            else:
                with self.assertRaises(ValueError):
                    pins.unpack(archive, asset, self.output)
                self.assertFalse(self.output.exists())
