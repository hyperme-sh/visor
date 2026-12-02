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
use HTTPS without embedded credentials or fragments. On `/feed/squad`, pass
the minted Squad ID as the first query parameter, `forum`. To open a task in
that Squad, append `task` with its canonical UUID. Then append any of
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

These actions open an existing forum thread or workspace. They do not enroll a
forum bot or deliver tasks; that transport remains tracked in #31. Native
PowerShell/WSL launch and the shared nest destination remain in #18/#25/#88.
