# Visor canary cohort results

The Visor result contract records the exact downloadable client builds compared
on one registered cohort. It keeps current and candidate observations separate
and records downgrade and roll-forward as independent outcomes. The report
describes the binaries and service revisions observed by CI. Serving TEST
services continue to follow their moving channels.

## Result input

Use schema version 1. One record covers one cohort, environment, platform,
architecture, and CI run attempt.

| Field | Value |
| --- | --- |
| `schema_version` | `1` |
| `cohort` | The registered cohort's identifier, such as `visor-desktop-cohort` |
| `platform` | `linux`, `macos`, `windows`, `android` or `ios` |
| `architecture` | `x86_64` or `arm64`. Map the `aarch64` packaging label to `arm64`. |
| `device` | `physical`, `virtual` or `unavailable` |
| `environment` | `test` or `production` |
| `run_url` | Exact GitHub Actions attempt in Infra or Visor |
| `current`, `candidate` | Build objects, or `null` when the build is unavailable |
| `services` | Serving service identifiers mapped to the full Git commits observed by the run |
| `observations` | Completed case outcomes. Omit any case the run could not perform. |

A build object contains `channel` (`ci`, `test` or `production`), the exact
`version`, the full source `revision`, the download's `digest` prefixed with
`sha256:`, and `signing` (`verified`, `unsigned` or `unavailable`). CI and TEST
desktop packages may use the existing `~ci.<12-character revision>` suffix.
Keep the Linux package release suffix too, as in `0.3.1~ci.123456789abc-1`.
Mobile records use the installed app's version and include its
`build_number` as a string.

Desktop records use the serving Host, Gateway and Portal revisions. Mobile
records use Host, Gateway, Plane, Conductor and AIuditor. Use the keys `host`,
`gateway`, `portal`, `plane`, `conductor` and `aiuditor` as applicable. Record
one serving revision per service so both client builds are compared against
the same service set. Make a separate record when that set changes.

`observations.current` and `observations.candidate` each accept the keys
`sign_in`, `device_discovery`, `renter_admission`, `session` and `reconnect`.
Use `session` for establishment and shutdown of the client session or tunnel.
`observations.downgrade` is the outcome of candidate to current.
`observations.roll_forward` is the outcome of current to candidate after
the downgrade. Each performed case has the value `passed` or `failed`.

## Offline reporting

The formatter reads an existing CI result file and prints the report. It does
not start a client, contact a service, or select a deployment.

```sh
python3 ci/release/cohort_report.py cohort-results.json
```

Missing observations are `blocked`. Missing signing blocks macOS, Windows
and phone coverage, even when unsigned build contracts pass. Phone coverage
requires a physical device. A missing current artifact blocks both
transitions while candidate observations can still be recorded. Each
transition requires distinct download digests. A recorded failure makes the
report `failed`. A contradictory pass or malformed input exits with an error.
Keep only the structured identities and statuses in the file.

## Cohort ownership

Infra owns scheduling, fixture admission and cleanup. The
[desktop cohort declaration](https://github.com/FyberLabs/infra/tree/main/config/preparation/visor-desktop-cohort)
is inactive. [Host enrollment](https://github.com/hyperme-sh/host/issues/245),
[Gateway tunnel continuity](https://github.com/hyperme-sh/gateway/issues/82)
and [Portal renter admission](https://github.com/hyperme-sh/controlplane-portal/issues/200)
remain tracked by those services. [Visor #84](https://github.com/hyperme-sh/visor/issues/84)
tracks desktop signing. A report can record blocked coverage while these
dependencies are pending.
