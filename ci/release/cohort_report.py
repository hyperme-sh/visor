"""Summarize recorded Visor cohort results without starting a test or deployment."""
import argparse
import json
from pathlib import Path
import re

from release_record import SHA, VERSION


CLIENTS = {
    "linux": "desktop", "macos": "desktop", "windows": "desktop",
    "android": "mobile", "ios": "mobile",
}
SERVICES = {
    "desktop": {"host", "gateway", "portal"},
    "mobile": {"host", "gateway", "plane", "conductor", "aiuditor"},
}
BUILDS = ("current", "candidate")
STEPS = ("sign_in", "device_discovery", "renter_admission", "session", "reconnect")
TRANSITIONS = ("downgrade", "roll_forward")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
COHORT = re.compile(r"[a-z0-9][a-z0-9-]{0,62}")
MOBILE_VERSION = re.compile(r"[0-9]+\.[0-9]+(?:\.[0-9]+)?")
BUILD_NUMBER = re.compile(r"[0-9]+(?:\.[0-9]+){0,2}")
RUN_URL = re.compile(
    r"https://github\.com/(?:FyberLabs/infra|hyperme-sh/visor)/actions/runs/"
    r"[1-9][0-9]*/attempts/[1-9][0-9]*"
)
MAX_INPUT = 16 * 1024


def fields(value, required, optional=()):
    return (isinstance(value, dict) and required <= value.keys()
            and value.keys() <= required | set(optional))


def matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def check_build(build, platform):
    if build is None:
        return
    required = {"channel", "version", "revision", "digest", "signing"}
    mobile = CLIENTS[platform] == "mobile"
    if mobile:
        required.add("build_number")
    if not fields(build, required):
        raise ValueError("Invalid client build fields")
    if (build["channel"] not in ("ci", "test", "production")
            or not matches(SHA, build["revision"])
            or not matches(DIGEST, build["digest"])
            or build["signing"] not in ("verified", "unsigned", "unavailable")
            or not isinstance(build["version"], str)):
        raise ValueError("Invalid client build identity")
    if mobile:
        if (not matches(MOBILE_VERSION, build["version"])
                or not matches(BUILD_NUMBER, build["build_number"])):
            raise ValueError("Expected a native mobile version and build number")
        return
    version = build["version"]
    if platform == "linux":
        version = re.sub(r"-[0-9]+$", "", version)
    suffix = "~ci." + build["revision"][:12]
    if build["channel"] in ("ci", "test"):
        version = version.removesuffix(suffix)
    if not matches(VERSION, version):
        raise ValueError("Expected a client version matching its build revision")


def check_observations(values, keys):
    if not fields(values, set(), keys):
        raise ValueError("Unknown cohort observation")
    if any(value not in ("passed", "failed") for value in values.values()):
        raise ValueError("Expected a recorded pass or failure")


def build_blockers(build, platform, device, services):
    blockers = []
    if build is None:
        blockers.append("artifact_unavailable")
    elif platform != "linux" and build["signing"] != "verified":
        blockers.append("signing_unavailable")
    if CLIENTS[platform] == "mobile" and device != "physical":
        blockers.append("physical_device_unavailable")
    elif device == "unavailable":
        blockers.append("device_unavailable")
    if SERVICES[CLIENTS[platform]] - services.keys():
        blockers.append("service_revision_unavailable")
    return blockers


def outcome(observations, key, blockers):
    observed = observations.get(key)
    if observed == "failed":
        return {"status": "failed"}
    if observed == "passed":
        if blockers:
            raise ValueError(f"Pass for {key} conflicts with {', '.join(blockers)}")
        return {"status": "passed"}
    return {"status": "blocked", "reasons": blockers or ["not_run"]}


def report(record):
    """Return a summary of one platform's current and candidate client results."""
    if not fields(record, {"schema_version", "cohort", "platform", "architecture", "device",
                           "environment", "run_url", "services", "current", "candidate",
                           "observations"}):
        raise ValueError("Invalid cohort fields")
    platform = record["platform"]
    if (type(record["schema_version"]) is not int or record["schema_version"] != 1
            or not matches(COHORT, record["cohort"])
            or not isinstance(platform, str) or platform not in CLIENTS
            or record["architecture"] not in ("x86_64", "arm64")
            or record["device"] not in ("physical", "virtual", "unavailable")
            or (CLIENTS[platform] == "mobile" and record["device"] == "physical"
                and record["architecture"] != "arm64")
            or record["environment"] not in ("test", "production")
            or not matches(RUN_URL, record["run_url"])):
        raise ValueError("Invalid platform or run identity")
    services = record["services"]
    if (not fields(services, set(), SERVICES["desktop"] | SERVICES["mobile"])
            or any(not matches(SHA, revision) for revision in services.values())):
        raise ValueError("Expected exact service revisions")
    observations = record["observations"]
    if not fields(observations, set(), (*BUILDS, *TRANSITIONS)):
        raise ValueError("Unknown cohort observation")
    check_observations({key: observations[key] for key in TRANSITIONS if key in observations},
                       TRANSITIONS)

    results = {}
    transition_blockers = []
    for side in BUILDS:
        build = record[side]
        check_build(build, platform)
        observed = observations.get(side, {})
        check_observations(observed, STEPS)
        blockers = build_blockers(build, platform, record["device"], services)
        transition_blockers.extend(blockers)
        results[side] = {step: outcome(observed, step, blockers) for step in STEPS}

    transition_blockers = list(dict.fromkeys(transition_blockers))
    if not transition_blockers and record["current"]["digest"] == record["candidate"]["digest"]:
        transition_blockers.append("same_artifact")
    for transition in TRANSITIONS:
        results[transition] = outcome(observations, transition, transition_blockers)

    statuses = {row["status"] for side in BUILDS for row in results[side].values()}
    statuses.update(results[transition]["status"] for transition in TRANSITIONS)
    status = next(value for value in ("failed", "blocked", "passed") if value in statuses)
    identity = {key: value for key, value in record.items() if key != "observations"}
    return dict(identity, client=CLIENTS[platform], status=status, results=results)


def unique_fields(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("Duplicate cohort field")
    return obj


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("record", type=Path)
    args = parser.parse_args()
    try:
        with args.record.open("rb") as stream:
            data = stream.read(MAX_INPUT + 1)
        if len(data) > MAX_INPUT:
            raise ValueError("Cohort record is too large")
        results = report(json.loads(data, object_pairs_hook=unique_fields))
    except (OSError, ValueError, RecursionError) as error:
        parser.exit(2, f"Invalid cohort record: {error}\n")
    print(json.dumps(results, indent=2))


if __name__ == "__main__":
    main()
