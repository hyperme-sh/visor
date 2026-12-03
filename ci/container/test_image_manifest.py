import copy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from image_manifest import validate

REVISION = "a" * 40
IMAGE = {
    "Id": "sha256:" + "b" * 64,
    "Os": "linux", "Architecture": "arm64",
    "Config": {
        "User": "1000:1000",
        "Labels": {"org.opencontainers.image.revision": REVISION},
        "Entrypoint": ["/usr/bin/tini", "--", "/usr/bin/dbus-run-session", "--", "/usr/local/bin/visor-container"],
        "Healthcheck": {"Test": ["CMD", "visor-health"]},
    },
}


class ManifestContract(unittest.TestCase):
    def test_native_platform_and_source_are_recorded(self):
        for architecture in ("amd64", "arm64"):
            image = copy.deepcopy(IMAGE)
            image["Architecture"] = architecture
            result = validate(image, architecture, REVISION)
            self.assertEqual(result["platform"], f"linux/{architecture}")
            self.assertEqual(result["image_id"], image["Id"])
            self.assertEqual(result["source_revision"], REVISION)

    def test_wrong_platform_or_revision_is_refused(self):
        for image in ({**IMAGE, "Architecture": "amd64"}, {**IMAGE, "Os": "windows"}, {**IMAGE, "Id": "latest"}):
            with self.assertRaises(ValueError):
                validate(image, "arm64", REVISION)
        for revision in ("main", "c" * 40):
            with self.assertRaises(ValueError):
                validate(IMAGE, "arm64", revision)

    def test_weakened_runtime_contract_is_refused(self):
        for key, value in (("User", "root"), ("User", ""), ("Entrypoint", ["sh"]), ("Healthcheck", {}), ("ExposedPorts", {"80/tcp": {}}), ("Volumes", {"/var/run/docker.sock": {}}), ("Labels", {})):
            with self.subTest(key=key, value=value):
                image = copy.deepcopy(IMAGE)
                image["Config"][key] = value
                with self.assertRaises(ValueError):
                    validate(image, "arm64", REVISION)


    def test_cli_hashes_only_the_fixed_archive_and_refuses_links(self):
        script = Path(__file__).resolve().with_name("image_manifest.py")
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            archive = directory / "visor-container-arm64.tar.gz"
            archive.write_bytes(b"synthetic archive")

            def manifest():
                return subprocess.run(
                    [sys.executable, str(script), "arm64", REVISION],
                    cwd=directory, input=json.dumps([IMAGE]), capture_output=True, text=True,
                )

            result = manifest()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout)["archive"], {
                "name": archive.name,
                "sha256": hashlib.sha256(b"synthetic archive").hexdigest(),
                "bytes": len(b"synthetic archive"),
            })
            target = directory / "different-file"
            archive.rename(target)
            archive.symlink_to(target)
            self.assertNotEqual(manifest().returncode, 0)

    def test_fixture_rejects_an_invalid_project_before_starting_docker(self):
        script = Path(__file__).resolve().with_name("qualify.py")
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "output"
            result = subprocess.run(
                [sys.executable, str(script), "invalid/project", "--image", "fixture",
                 "--output", str(output)],
                capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("expected a Compose project name", result.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
