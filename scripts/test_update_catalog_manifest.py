#!/usr/bin/env python3
import importlib.util
import io
import json
import tarfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "update-catalog-manifest.py"
spec = importlib.util.spec_from_file_location("update_catalog_manifest", SCRIPT)
manifest_tool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manifest_tool)


def lgsm_tarball(configs: dict[str, str]) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        for name, text in configs.items():
            data = text.encode("utf-8")
            info = tarfile.TarInfo(
                f"LinuxGSM-master/lgsm/config-default/config-lgsm/{name}/_default.cfg"
            )
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


class WindowsGsmTest(unittest.TestCase):
    def test_drops_beta_test_and_invalid_rows(self):
        body = json.dumps(
            [
                {"appid": 740, "name": "Counter-Strike Dedicated Server"},
                {"appid": 123, "name": "Foo Beta Dedicated Server"},
                {"appid": 124, "name": "Bar Test Server"},
                {"appid": 0, "name": "Zero"},
                {"appid": 125, "name": "  "},
                {"name": "No id"},
            ]
        ).encode()
        self.assertEqual(
            manifest_tool.parse_windowsgsm(body),
            [(740, "Counter-Strike Dedicated Server")],
        )


class LinuxGsmTest(unittest.TestCase):
    def test_parses_appid_and_gamename(self):
        tarball = lgsm_tarball(
            {
                "vhserver": 'appid="896660"\ngamename="Valheim"\n',
                "mcserver": 'gamename="Minecraft"\n',
            }
        )
        self.assertEqual(
            manifest_tool.parse_linuxgsm(tarball), [(896660, "Valheim")]
        )

    def test_first_sorted_config_wins_a_shared_appid(self):
        tarball = lgsm_tarball(
            {
                "zserver": 'appid="90"\ngamename="Zed"\n',
                "aserver": 'appid="90"\ngamename="Ace"\n',
            }
        )
        self.assertEqual(manifest_tool.parse_linuxgsm(tarball), [(90, "Ace")])


class BuildManifestTest(unittest.TestCase):
    def test_priority_and_dedupe(self):
        curated = {"name": "Test", "entries": [{"appId": 10, "name": "Curated"}]}
        manifest, kept = manifest_tool.build_manifest(
            curated,
            {1},
            [(1, "Builtin"), (2, "WindowsGSM"), (10, "Dup"), (3, "WindowsGSM 2")],
            [(2, "LinuxGSM dup"), (4, "LinuxGSM")],
        )
        self.assertEqual(
            [entry["appId"] for entry in manifest["entries"]], [10, 2, 3, 4]
        )
        self.assertEqual(manifest["entries"][0]["name"], "Curated")
        self.assertEqual(kept, {"curated": 1, "windowsgsm": 2, "linuxgsm": 1})

    def test_validate_rejects_duplicate_app_ids(self):
        manifest = {
            "schemaVersion": 1,
            "name": "Test",
            "entries": [{"appId": 1, "name": "a"}, {"appId": 1, "name": "b"}],
        }
        with self.assertRaises(SystemExit):
            manifest_tool.validate(manifest, json.dumps(manifest))

    def test_validate_rejects_an_empty_manifest(self):
        manifest = {"schemaVersion": 1, "name": "Test", "entries": []}
        with self.assertRaises(SystemExit):
            manifest_tool.validate(manifest, json.dumps(manifest))


if __name__ == "__main__":
    unittest.main()
