# Session destinations

The Linux companion menu offers **Session CLI**, **Session forum**, and
**Session in VS Code** while a session is open. These actions are also available
from the menu on the compact bug icon. The CLI sends prompts to the existing
session. The other destinations are explicitly configured by the local user in
`companion.toml` inside the Hypermesh config directory:

```toml
[sessions."00000000-0000-4000-8000-000000000001"]
forum_url = "https://your-forum.example/t/your-thread"
workspace = "/home/you/projects/your-workspace"
```

Use the UUID of the session shown by Visor. Missing configuration produces a
setup message; an action never falls back to another session. Forum URLs must
use HTTPS without embedded credentials or fragments. For a Squad project task,
use `/feed/squad?forum=<forum-id>&task=<task-id>` with the forum ID and the
canonical Squad task UUID. Append any of
`briefRevision`, `workbookRevision`, and `previewRevision` once with the
canonical UUID of the revision to open. A preview link can also select a source
revision. The desktop browser uses its own login, and Squad checks the user's
current access before displaying the task or a revision.
The workspace must be an existing absolute directory, and VS Code's `code`
command must be available. Both actions pass one literal argument without a
shell or command template. Session purpose, task payload and model output do
not configure these destinations.

The native macOS status menu also offers **Session forum** and **Session in
VS Code**. It reads the same per-session configuration and checks the selected
session again when clicked. macOS opens the browser or installed Visual Studio
Code application through its desktop API; it does not require the `code`
command. A switched or closed session cannot launch a stale destination.

## Open the Squad forum

Click the compact Linux icon or the macOS or Windows status icon with a
session open. The companion menu also offers **Open Squad forum**. Right-click
the icon for controls. On Linux a click still follows the automation prompt
when desktop access needs attention.

Use the Squad's **Agent access** page to enroll the agent with Visor nest
access, then put `squad-nest.json` in the Visor config directory. The directory
and file must be private to your desktop account. Configure one current set
with these fields:

| Field | Value |
| --- | --- |
| `origin` | Canonical HTTPS site origin, with no trailing slash |
| `forum` | Minted forum ID copied from the Squad URL |
| `tenant`, `machineId`, `setId`, `setGeneration` | Site tenant UUID and owner-assigned machine, set and set-generation UUIDs |
| `native` | Object with the enrolled SEA `principal`, owner-assigned UUIDs for `companion` and `generation`, and the current Visor `session` UUID |
| `managed` | Optional array of objects in the same format, using the allocation coordinates shown by Linux companion management |
| `external` | Optional array of SEA public principals participating outside the machine |
| `bearerProvider` | Object with an absolute executable path in `program` and an optional array of literal `args` |

Use the enrolled s3r.ch agent client as the provider. Its arguments should
invoke `IDENTITY_CONFIG session --visor-nest` with the identity configuration
for the same HTTPS origin and forum. Keep the agent's key in the client's
private identity store. The provider writes only the short-lived bearer to
stdout. The desktop uses it once for the forum resolver, opens the returned
forum URL using your browser's login, and never gives the browser the bearer.

If this session has a Squad task link in `companion.toml`, the nest opens
that task and its selected revisions after the resolver confirms the current
set. The link must match the resolved Squad and site. Without a task link,
the nest opens the Squad overview.

The resolver sends the configured set for the current native session and
includes a registered Linux guest only while its exact allocation is active.
Update the registration and set generation when replacing a companion or
switching the native session. The site checks delegation and roster access.
A refused lookup or a session change gives Visor no URL to open.
