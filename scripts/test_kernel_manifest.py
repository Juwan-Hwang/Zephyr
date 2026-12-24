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
        self.assertEqual(pins.updated_manifest(tag, release), content)
        release['assets'][0]['digest'] = None
        with self.assertRaises(ValueError):
            pins.updated_manifest(tag, release)

    def test_mihomo_refresh_preserves_extension_pins(self):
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
