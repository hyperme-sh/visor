"""Offline contracts for the Visor canary cohort report."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import cohort_report


def build(channel, version, digit, signing="unsigned"):
    return {"channel": channel, "version": version, "revision": digit * 40,
            "digest": "sha256:" + digit * 64, "signing": signing}


def record(platform="linux", device="virtual"):
    item = {
        "schema_version": 1,
        "cohort": "visor-desktop-cohort" if platform == "linux" else "mobile-fixture",
        "platform": platform,
        "architecture": "arm64",
        "device": device,
        "environment": "test",
        "run_url": "https://github.com/FyberLabs/infra/actions/runs/123/attempts/2",
        "services": dict.fromkeys(cohort_report.SERVICES[cohort_report.CLIENTS[platform]], "a" * 40),
        "current": build("test", "0.3.1", "b"),
        "candidate": build("ci", "0.3.2~ci." + "c" * 12, "c"),
        "observations": {},
    }
    if cohort_report.CLIENTS[platform] == "mobile":
        item["current"].update(version="1.0", build_number="1")
        item["candidate"].update(version="1.0", build_number="2")
    return item


class CohortReportTests(unittest.TestCase):
    def test_records_both_builds_and_each_direction_against_the_same_revisions(self):
        item = record()
        item["observations"] = {
            "current": dict.fromkeys(cohort_report.STEPS, "passed"),
            "candidate": dict.fromkeys(cohort_report.STEPS, "passed"),
            "downgrade": "passed",
            "roll_forward": "passed",
        }
        result = cohort_report.report(item)
        self.assertEqual(result["status"], "passed")
        self.assertEqual(result["client"], "desktop")
        self.assertEqual(result["platform"], "linux")
        self.assertEqual(result["architecture"], "arm64")
        self.assertEqual(result["cohort"], "visor-desktop-cohort")
        self.assertEqual(result["services"], item["services"])
        self.assertEqual(result["run_url"], item["run_url"])
        self.assertEqual(result["current"], item["current"])
        self.assertEqual(result["candidate"], item["candidate"])
        self.assertEqual(result["results"]["downgrade"], {"status": "passed"})
        self.assertEqual(result["results"]["roll_forward"], {"status": "passed"})

    def test_missing_signed_physical_phone_is_blocked(self):
        item = record("ios")
        result = cohort_report.report(item)
        self.assertEqual(result["status"], "blocked")
        self.assertEqual(result["client"], "mobile")
        expected = {"status": "blocked",
                    "reasons": ["signing_unavailable", "physical_device_unavailable"]}
        self.assertEqual(result["results"]["candidate"]["session"], expected)
        self.assertEqual(result["results"]["downgrade"], expected)
        item["observations"]["candidate"] = {"session": "passed"}
        with self.assertRaisesRegex(ValueError, "physical_device_unavailable"):
            cohort_report.report(item)

    def test_linux_package_versions_keep_their_release_suffix(self):
        item = record()
        item["current"]["version"] = "0.3.1-1"
        item["candidate"]["version"] = "0.3.2~ci." + "c" * 12 + "-1"
        result = cohort_report.report(item)
        self.assertEqual(result["current"]["version"], "0.3.1-1")
        self.assertEqual(result["candidate"]["version"], item["candidate"]["version"])
        item["candidate"]["version"] = "0.3.2~ci." + "b" * 12 + "-1"
        with self.assertRaisesRegex(ValueError, "matching its build revision"):
            cohort_report.report(item)

    def test_a_signed_physical_phone_keeps_its_recorded_result(self):
        item = record("android", "physical")
        item["candidate"]["signing"] = "verified"
        item["observations"]["candidate"] = {"sign_in": "passed"}
        result = cohort_report.report(item)
        self.assertEqual(result["candidate"]["version"], "1.0")
        self.assertEqual(result["candidate"]["build_number"], "2")
        self.assertEqual(result["results"]["candidate"]["sign_in"], {"status": "passed"})
        self.assertEqual(result["results"]["candidate"]["reconnect"]["reasons"], ["not_run"])
        self.assertEqual(result["results"]["current"]["reconnect"]["reasons"], ["signing_unavailable"])

    def test_missing_baseline_does_not_hide_candidate_results(self):
        item = record()
        item["current"] = None
        item["observations"] = {"candidate": {"reconnect": "failed", "session": "passed"}}
        result = cohort_report.report(item)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["results"]["candidate"]["reconnect"], {"status": "failed"})
        self.assertEqual(result["results"]["candidate"]["session"], {"status": "passed"})
        self.assertEqual(result["results"]["current"]["session"]["reasons"], ["artifact_unavailable"])
        for transition in cohort_report.TRANSITIONS:
            self.assertEqual(result["results"][transition]["reasons"], ["artifact_unavailable"])

    def test_no_transition_pass_with_identical_download_bytes(self):
        item = record()
        item["candidate"]["digest"] = item["current"]["digest"]
        result = cohort_report.report(item)
        self.assertEqual(result["results"]["roll_forward"]["reasons"], ["same_artifact"])
        item["observations"]["downgrade"] = "passed"
        with self.assertRaisesRegex(ValueError, "same_artifact"):
            cohort_report.report(item)

    def test_missing_serving_revision_blocks_compatibility(self):
        item = record()
        del item["services"]["gateway"]
        result = cohort_report.report(item)
        self.assertEqual(result["results"]["current"]["session"]["reasons"],
                         ["service_revision_unavailable"])
        self.assertEqual(result["results"]["roll_forward"]["reasons"],
                         ["service_revision_unavailable"])

    def test_rejects_inexact_builds_and_raw_diagnostics(self):
        for key, value in (("revision", "main"), ("digest", "latest"),
                           ("version", "0.3.2~ci." + "b" * 12),
                           ("channel", "unknown")):
            with self.subTest(field=key):
                item = record()
                item["candidate"][key] = value
                with self.assertRaises(ValueError):
                    cohort_report.report(item)
        item = record()
        item["observations"] = {"candidate": {"reconnect": "arbitrary log"}}
        with self.assertRaisesRegex(ValueError, "recorded pass or failure"):
            cohort_report.report(item)
        item = record("ios", "physical")
        del item["candidate"]["build_number"]
        with self.assertRaisesRegex(ValueError, "client build fields"):
            cohort_report.report(item)

    def test_cli_emits_a_blocked_report_and_rejects_duplicate_fields(self):
        script = Path(cohort_report.__file__)
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "input.json"
            item = record()
            path.write_text(json.dumps(item))
            result = subprocess.run([sys.executable, str(script), str(path)],
                                    check=True, capture_output=True, text=True)
            self.assertEqual(json.loads(result.stdout)["status"], "blocked")
            path.write_text('{"schema_version": 1, "schema_version": 2}')
            result = subprocess.run([sys.executable, str(script), str(path)],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stdout, "")
            self.assertIn("Duplicate cohort field", result.stderr)
