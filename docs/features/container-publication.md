# Container image publication

Visor publishes its private desktop bot image to `ghcr.io/hyperme-sh/hypermesh-visor` from `.github/workflows/container.yml`. This page is the durable contract for tag names and publication rules.

## Immutable source tags

Each successful main build that passes native image contracts publishes a **multi-arch OCI index** tagged:

`ghcr.io/hyperme-sh/hypermesh-visor:sha-<full-40-char-git-commit>`

Platform-specific images are pushed as `sha-<revision>-amd64` and `sha-<revision>-arm64` while assembling that index. The `sha-<revision>` tag is **immutable**: CI looks up the tag in the registry before writing. If it already exists, publication **reuses** the existing index and does not overwrite it, but still checks the downloaded archives against the registry bytes.

Reruns therefore cannot retarget `sha-<revision>` to different digests.

## `:latest`

`:latest` is updated only when **all** of the following hold:

1. The workflow run is a `push` to `refs/heads/main`.
2. `GITHUB_SHA` equals the **live** remote `main` tip, resolved with `git ls-remote origin refs/heads/main` immediately before publish (not the checkout’s local `origin/main` ref, which follows the event SHA on reruns).
3. The immutable `sha-<revision>` index for that commit is present in the registry with the expected digest immediately before `:latest` is moved.

Stale reruns of an older main commit do not roll `:latest` backward.

## Version tags (`vX.Y.Z`)

Explicit semver container tags are published **only** from git tag pushes matching `v[0-9]+.[0-9]+.[0-9]+` on commits that are ancestors of `main`. The `publish-version` job retags the existing `sha-<GITHUB_SHA>` index; it does not rebuild the image and does not move `:latest`.

## Retired aliases

`:test` and `:prod` are not published or referenced in this repository. Historical signed TEST records may still name `test-<revision>` image selectors; promotion accepts those records while new publications record `sha-<revision>`.

## Operator selection

Compose and the companion default to `ghcr.io/hyperme-sh/hypermesh-visor:latest` for rolling TEST-style use, or `sha-<revision>` / `vX.Y.Z` when a fixed build is required. See `container/README.md` for local pull and verification steps.