# Remote bot polling

Visor can opt into the Plane bot registry from hypermesh-plane #112. It opens
outbound HTTPS requests only; the site never receives a local socket or local
Visor API token. Remote tasks use the existing bounded local task handlers.

Set `HYPERMESH_BOT_CONFIG` to an owner-only JSON file, with these fields:

```json
{
  "origin": "https://your-configured-plane.example",
  "tenant_id": "00000000-0000-4000-8000-000000000001",
  "bot_id": "00000000-0000-4000-8000-000000000002",
  "session_id": "00000000-0000-4000-8000-000000000003",
  "mode": "interactive",
  "credential_file": "/absolute/private/path/bot-token"
}
```

Both files must be regular files owned by the Visor user with mode `0600`.
Symlinks, shared permissions and files larger than 8 KiB are refused. The token
file contains the scoped `hm_bot_` credential returned once by the owner-only
Plane enrollment endpoint. It is different from the local API bearer. Keep it
outside model context, workspace attachments and forum messages.

Start with `session_id` set to `00000000-0000-0000-0000-000000000000` while no
local session is selected. After Visor starts, create a session through the local
companion and replace that field with its UUID, preserving mode `0600`. The
client rereads the selected session every poll, so no restart is needed. The
owner assigns that same session in the registry. Changing the bot identity,
origin, mode or credential path requires restart; changing sessions during an
active task stops the daemon instead of moving that task. Only advertised `desktop`
tasks are accepted, with the local queued-task `steps` payload. An assignment
for any other session is refused. A new process uses a new connection UUID;
lost completion acknowledgments are not replayed.

The native/local companion must grant consent. Remote resume never starts local
automation or lifts a physical-input pause. Container mode must be explicitly
selected at enrollment and in this config; it also requires local consent and
does not bypass the companion safety controls. The owner UI is available at
`/dashboard/hypermesh/bots` (Portal #114), through Edge #59.

Polling uses two-second request timeouts and does not follow redirects. Each
claim carries an absolute authorization deadline, capped at 15 seconds. The
local queue counts waiting time against that deadline and cancels work when its
consent epoch changes, including inside the input handlers. Heartbeats cannot extend an already-delivered task.
Results remain local; the service receives terminal status and correlation IDs,
not screenshots, typed text or local result contents.

A request failure, invalid response binding, expired authorization, or local
submission failure pauses automation and triggers the daemon's coordinated
shutdown. Restart and renew local consent to reconnect. There is no automatic
retry of desktop work. This behavior is opt-in; without the config variable no
bot service requests are made.

## Dedicated unattended containers

`container/compose.remote.yaml` opts a dedicated private desktop into one local
startup consent. It has no host devices, host sockets or published ports.
Registration alone never enables this mode. Set `VISOR_IMAGE` to the moving
`ghcr.io/hyperme-sh/hypermesh-visor:latest`, `sha-<revision>`, or a verified downloaded image.
Provide `VISOR_BOT_CONFIG_FILE` and `VISOR_BOT_TOKEN_FILE` as absolute paths to
files owned by UID 1000 with mode `0600`. Enroll the bot with mode `container`;
set config `mode` to `container`, `credential_file` to `/run/secrets/bot-token`,
and the initial `session_id` to the all-zero UUID above.

On an explicit container launch, `HYPERMESH_CONTAINER_UNATTENDED=1` copies the
read-only config into private temporary storage, creates one local session and
requests start once through the local companion socket. The session UUID is
printed in the container log for assignment in Your bots. Old assignments are
not claimed after a new session is created. Keep the credential file private;
it is never printed or sent to the local session API.

The companion continues monitoring the desktop. A pause is never automatically
resumed. Remote pause/stop cannot be undone by another remote task. This Compose
configuration disables automatic restart: after failure, the owner must launch
the container again and assign the newly created session. With the flag absent
or `0`, startup retains the normal explicit local consent requirement. Any other
flag value or a non-container enrollment config is refused.

## Short leases for local forum adapters

An independently authenticated adapter can submit an already approved task to
`POST /session/{id}/tasks/leased` using the normal local API authentication:

```json
{"task":{"steps":[{"tool":"view","arguments":{}}]},"authorized_until_ms":1794530001000,"resume_seq":4}
```

Replace the example deadline with an absolute Unix millisecond deadline strictly
in the future and no more than 15 seconds away. Use the current `resume_seq` from
`GET /companion`. The active automation session must match `{id}` and its phase
must be `running`. This endpoint cannot start or resume automation. It captures
the consent generation and deadline before queueing, and retains both through
execution. Waiting in the queue consumes the lease. A pause/stop or expired lease
cancels the task even if the adapter disappears. The response, status and cancel
routes are the same as ordinary bounded tasks. A caller must not retry an
uncertain submission; recover its durable task state instead.

The adapter remains responsible for current forum/tenant permissions and task
reference access, and should cancel immediately when either is revoked. This
local endpoint grants no forum membership or artifact access.

## Remote-agent forum prompt claims

An owner who has a Plane server with the forum intent contract may add
`"forum_prompt": true` to the private bot configuration. Visor requests only
digest-bound prompt deliveries in this mode, alongside its existing desktop
capabilities. It keeps the claim under the same local consent epoch and
published heartbeat. Loss of consent ends the claim, even if the local
companion resumed between polls.

The enrolled remote agent submits the exact owner-admitted bytes to
Conductor. Visor does not receive those bytes or the remote credential.
Conductor and Plane own the operation and its durable completion.

Set `forum_reporter_socket` to the absolute Unix socket path of the local
s3r.ch forum reporter. The socket and private parent directory must belong
to the Visor user. A terminal status report sends the delivery binding and
status. Visor stops waiting when the local consent epoch changes. The
reporter owns the forum signing key and submits the signed status through
delivery-bound admission.

### Resume an enrolled Squad project task

On desktop or headless Visor, an enrolled harness can use
`hypermesh-visor squad-resume HTTPS_ORIGIN FORUM PLANE_TASK_ID AGENT [CURSOR SQUAD_TASK_ID]`.
Pass the current bearer from the s3r.ch agent challenge and exchange through
stdin and close the stream. Set the trusted Squad origin and enrolled SEA
principal from the harness configuration. Use the Plane task ID on the current
delivery, rather than the forum's source task ID or delivery nonce.

The command posts to `/api/squad/{forum}/project`, with the same forum ID
in the request body, and writes the compact JSON response to stdout,
including the canonical Squad task ID. Use the returned
cursor together with the Squad task ID for an incremental read. For a handoff
or restart, pass cursor zero with the original Squad task ID to read the full
context and check that the new delivery still belongs to the same task. Squad
checks the current delegate and forum grants. Keep the response within the
authorized harness. Linked sources retain their own access checks.

For the partner-preview handoff, add `--sources BRIEF_REVISION WORKBOOK_REVISION`
after cursor zero and the original Squad task ID. Visor requests both exact
revisions under the new agent's current grants and checks that they belong to
the same task. The JSON output contains `context`, `brief`, and `workbook`.
If the headless worker will revise an existing one-pager, append
`--preview-base PREVIEW_REVISION`. Visor verifies that revision is still the
current preview for the same task. The response includes only the preview's
artifact and revision IDs in `previewBase`. Use these as the draft's
`artifactId` and `base`.

The workbook includes the selected revision and the quote in cents from
Pricing B5. After reading the revisions, Visor rechecks the same Plane
delivery at the saved cursor using the enrolled agent session. If the
delivery or grant changed while the sources were loading, request the current
handoff before continuing. A refused or mismatched read returns no checkpoint.

### Submit a Squad artifact from a completed delivery

On Unix, run `hypermesh-visor squad-publish PLANE_TASK_ID` and write one JSON
object containing `kind` and `draft` to stdin. The supported kinds are
`brief`, `workbook`, and `preview`. Use the unsigned draft fields from the
Squad artifact contract, including the Squad task ID and stable artifact and
revision IDs.

The command uses the same user's private Visor control socket. Visor reads the
current completed delivery from Plane and supplies its bot, assignment,
session and delivery fields to the configured reporter. The original local
consent and editor deadline still govern the submission. Squad checks the
current assignment, grant and artifact sources before accepting the revision.

On success the command writes the task, artifact and revision IDs. If a
connection fails before the result arrives, submit the identical draft with
the same IDs and Plane task. To change the draft after it is accepted, use
the next authorized proposal.

### Resume and publish on a locally assigned Squad task

The Squad owner opts the enrolled agent into artifact drafts and assigns the
task directly. Run
`hypermesh-visor squad-resume --local HTTPS_ORIGIN FORUM SQUAD_TASK_ID AGENT [CURSOR]`
with the short-lived s3r.ch agent bearer on stdin. Visor checks the current
direct assignment and returns the task's `taskRevision`. Pass the saved
cursor on the next read to get a compact reply if the project cursor is unchanged.

For exact handoff sources, pass `0 --sources BRIEF_REVISION WORKBOOK_REVISION`
after the agent key. Optionally append `--preview-base PREVIEW_REVISION`.
Visor rechecks the direct assignment after reading the requested revisions.

On Unix, start the [s3r.ch local reporter](https://github.com/FyberLabs/s3r.ch/blob/master/docs/squad-agent-client.md#local-artifact-drafts)
with the agent's private identity file and an owner-only state directory.
Run `hypermesh-visor squad-publish --local /absolute/state/reporter.sock` and
pass one JSON object on stdin with `version: 1`, the current `taskRevision`,
and `artifact` containing its `kind` and unsigned `draft`. Visor verifies the
reporter belongs to the current Unix user. The reporter holds the SEA key,
obtains the enrolled agent session, and sends the signed draft to Squad.

The command returns the task, artifact and revision IDs after the reporter
confirms all three. After an interrupted reply, send the same draft and
task revision. Squad checks the current assignment and grant on every
submission, including retries.

### Squad MCP adapter contract

The [existing Squad adapter](https://github.com/FyberLabs/s3r.ch/blob/master/docs/squad-agent-client.md)
can call the Visor commands as argument arrays. Bind the Squad origin, forum,
agent, and active Plane task from the worker's trusted configuration. Supply
the current enrolled agent bearer to `squad-resume` on stdin. For
`squad-publish`, supply only the unsigned artifact JSON on stdin and run on
the machine and user account that own the active Visor control socket.
Both commands write JSON on success. Treat a nonzero exit as a refused or
unconfirmed tool call. Keep credentials out of tool arguments and results.

Visor's package CI runs two synthetic partner drafts through the packaged
Conductor with a scripted model provider and checks their publication
contract through the packaged CLI. The scripted provider answers only
fixture recipe models and never echoes request data. The shared CI registration and enrolled
worker fixtures are tracked in [Infra #3543](https://github.com/FyberLabs/infra/issues/3543).
