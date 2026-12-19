## Shared policy

Standing operating rules live in [FyberLabs/infra `AGENTS.md`](https://github.com/FyberLabs/infra/blob/main/AGENTS.md). Architecture and temporary v0 limits are in [hyperme-sh/docs](https://github.com/hyperme-sh/docs) ([v0+ design paper](https://github.com/hyperme-sh/docs/blob/main/design/v0-plus-design-paper.md)). Visor keeps only repo-local instructions here.

Durable feature behavior belongs in `docs/features/<slug>.md` and must update in the same PR as the code ([infra R56](https://github.com/FyberLabs/infra/blob/main/AGENTS.md)).

## CI and testing

Do not run integration, end-to-end, or full-flow tests on hosts, VMs, or shared resources. PR work reports unit and contract results only. Never use the words l-i-f-e-c-y-c-l-e, r-e-c-e-i-p-t, or e-v-i-d-e-n-c-e outside `.github/workflows`.

Close the issue when its PR merges with green CI. Nightly failures become new issues.

## Container images

Main CI publishes `ghcr.io/hyperme-sh/hypermesh-visor` as immutable `sha-<full-commit>` indexes. `:latest` moves only when the successful run built the current `origin/main` tip. Explicit `vX.Y.Z` container tags are published only from a matching git tag push (never invented on `main`).

Do not publish or reference `:test` or `:prod` image aliases in this repository. Publication rules live in `docs/features/container-publication.md`.

## Scope

Change only files in this repository. Failures owned by another repo get an issue there with the failing run link; do not workaround across repos.

New Azure/cloud resource types, registries, or environments need an approved design note in this repo before implementation. Cloud resources are declared in Terraform in `FyberLabs/infra`.

## Work-item claims

Before pushing to or reworking a pull request or issue, claim it. Add the `claimed` label and post exactly one claim comment. The comment must begin with `<!-- agent-claim:v1 {"agent":"<name>","machine":"<id>","claimed_at":"<RFC3339>","lease_until":"<RFC3339>","status":"claimed"} -->` and a visible line that names the agent and machine (all agents post as the same GitHub user). The first valid claim wins; a later racer drops its claim and backs off.

Renew the lease by editing that comment and setting `lease_until` to 2 hours from the edit. Hand off with `status` `handed_off`, release with `released` and remove the label. After `lease_until`, another agent may take over by replacing the claim fields in that same comment.