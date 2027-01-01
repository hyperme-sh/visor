# Native macOS development app

The development app embeds the Rust daemon and Swift desktop backend in one
process. It provides a visible permission window and menu-bar Allow, Pause, Stop
and Quit controls. It is a development build for #18/#26; distribution signing
and notarization remain deferred in #84. The existing development bundle version
and identifier are unchanged.

CI builds the app on its native macOS runner, checks event mappings without
posting input, verifies that command-line bridge requests are refused, and runs
workspace unit and contract tests. A separate CI-only credential-store contract
uses a temporary keychain for the bundled CLI, checks write/replace/read/delete
and empty-token refusal, then restores the runner keychain settings. It runs on
GitHub-hosted macOS and the private single-job Apple silicon guest. The private
path requires both the designated workflow and the runner's ephemeral
registration. The contract uses fixture values without contacting an auth
service. The uploaded development ZIP contains the app, CLI, inverse MCP adapter and Conductor runtime,
with per-file SHA256 checksums and a source revision. See
[distribution instructions](DISTRIBUTION.md) for verification, use and removal. It targets the runner's macOS version and
architecture; it is not a universal or backwards-compatible release bundle.

## Development installation

Building the bundled Hypermesh CLI requires Go 1.26 or later. CI uses the
latest Go 1.26 patch on both Intel and Apple silicon runners.

An operator can build and install with:

```sh
bash native/macos/install-development.sh
```

This installs `~/Applications/Hypermesh Visor Development.app` and opens its
window. The installer refuses to replace an existing app. Local ad-hoc hardened
signing verifies bundle integrity; it is not Developer ID signing or notarization.
No permissions are granted by installation. Replacing the executable can require
permissions to be granted again. Quit and remove the app to uninstall it, and
remove its permission entries in System Settings if desired.

Use the window's explicit permission buttons for Screen Recording, Accessibility
and Input Monitoring. A local client must open a session using the control socket
shown in the window. Then the user must select Allow in the visible native UI.
Allow/Resume is bound to the session displayed when clicked. If that session
closes or selection changes before the daemon handles the request, approval is
refused; a replacement session needs a fresh click. Desktop access starts off. Pause, Stop, physical input, lost permissions, a lost
input monitor or an unavailable engine disable access. Closing the window quits
the app and releases held input. A pause caused by physical input resumes after
two minutes without further input, for the same locally approved session and
unchanged pause only. Held keys/buttons prevent timed resume. Any newer Pause or
Stop, session change/close, engine disconnect, lost permission/monitor, display
change, sleep or inactive user-session notification cancels it. Physical input
during a pending approval/resume also cancels that request. Explicit Pause and
Stop never arm the timer. Select Resume to continue after those cancellations.
If permission or input monitoring
is lost, both window and menu disable Allow/Resume and show a restart instruction.
Restore the permissions, quit and reopen the app, reopen a session, then select
Allow. Ordinary user pauses and display-layout changes remain resumable.

## Permission boundary and limitations

Only the embedded app can register the desktop callback. There is no external
bridge invocation, environment switch or callback-registration socket. External
control clients can pause but cannot lift the native pause. Same-user socket
access does not confer the app's internal companion authority.

The permission-bearing app refuses stdio MCP child processes until an isolated
worker is implemented. HTTP MCP adapters remain available. Capture and input
use the active displays in one logical-pixel rectangle, including displays left
of or above the primary monitor. Coordinates start at the rectangle's top-left;
gaps are black in captures and refuse pointer moves. Display layout changes pause
access and require Allow again. Captures are sequential across displays, not an
atomic snapshot. Layouts are bounded to 16 displays, 16,384 pixels per axis and
16,777,216 total logical pixels. Modifier shortcuts use
explicit US ANSI key identities; unsupported Unicode shortcuts fail. Plain text
uses Unicode events. Audio capture is unavailable.

The existing X11 companion is separate. Native animated companion parity,
isolated stdio workers and broader distribution support remain
follow-up work. No native desktop run is implied by the unit and contract results.

## Conductor prompt route

The native app selects the same-user Conductor Unix socket by default, under
`$HOME/Library/Caches/hypermesh/conductor/run/conductor.sock`.
`HYPERMESH_CONDUCTOR_SOCKET` overrides that absolute path. The socket and its
parent must be private to the user; kernel peer identity is checked before any
credential is sent. `HYPERMESH_CONDUCTOR_LEASE_ID` and `HYPERMESH_DEFAULT_MODEL`
preserve task scope and model selection. An unavailable socket reports an error.
The legacy `HYPERMESH_CONDUCTOR_ADDR` remains an explicit numeric loopback route;
combining it with an explicit socket is refused.

Use the distribution's `bin/hypermesh-visor` launcher for automatic bundled startup
with explicit configuration and journal paths. It starts Conductor outside the
permission-bearing app and passes a unique private socket to the app. See
[DISTRIBUTION.md](DISTRIBUTION.md) for startup, failure and shutdown behavior.
Opening the app directly remains available for an independently managed socket.
Managed `HYPERMESH_CONDUCTOR_CONFIG` and supervisor URL settings remain refused
inside the permission-bearing app.

The native menu-bar companion uses the bundled animated mascot for idle,
automation and disconnected states. Reduce Motion selects a still frame. Hover
shows session/engine state and the latest reported input/output token counts
when available; missing counts stay absent. Its menu retains explicit local
Allow/Resume, Pause and Stop controls. While the current session is running with desktop access allowed, a 48-point
animated bug follows the pointer in a nonactivating, click-through panel. It
uses AppKit screen coordinates across displays and is excluded from Visor screen
captures. Reduce Motion freezes its animation. Pause, Stop, session loss,
permission/monitor loss and Quit hide it; a crash removes the process's windows.
The system cursor stays visible and is never replaced or hidden. A missing sprite
bundle leaves the overlay absent without changing desktop permissions. Windows and isolated worker processes remain tracked in #18.

### Floating companion

A single movable bug icon stays available when the control window is minimized.
Drag its background border to move it. Click the bug for the same session-bound
Allow/Resume, Pause, Stop, forum and VS Code actions as the menu-bar companion;
Open control window restores onboarding and permission status. The menu-bar
Show floating companion toggle and the panel position persist across launches.
This surface does not create another agent or grant desktop access.

Use **Companion packs** in the menu bar or floating companion menu to choose
installed appearance and voice packs. Pack art is used in both companion views
and the automation overlay. **Mute** turns off recorded cues. See the
[companion pack guide](../../docs/companion-packs.md).

The icon animates with the current state and respects Reduce Motion. Below it,
up/down arrows show the latest reported response input/output token counts;
missing data says No usage. Hover shows the full counts and current status.
These are response counts, not a budget or task total. Both the floating panel
and the automation pointer overlay are excluded from captured frames. While
automation is allowed the panel passes clicks through to the underlying app;
physical input pauses automation and restores companion interaction. A removed
or rearranged display moves the panel back into a visible display area.

The bundled CLI opens HTTP(S) sign-in and checkout destinations through the
registered macOS browser. Browser launch failure falls back to device sign-in;
unattended sessions should choose device sign-in explicitly. Invalid or
non-web destinations are refused, and browser errors omit private URL values.

### MCP source review

The native menu opens MCP discovery and trust controls for configured profiles, known sources, or an explicitly selected configuration file. Preview displays source provenance without starting servers. Type `TRUST` to approve the reviewed snapshot, or `REVOKE` to revoke a profile. Changes apply to future sessions; existing sessions keep their attachments until closed. Desktop automation is paused while the review window is open, and desktop approval stays disabled until it closes. Secret values are hidden; inspect complete source files privately before approving. Native stdio workers remain unavailable.

### MCP connection controls

The menu's **MCP connections** window reads bounded attachment states and the
current app-matching reason without granting desktop access. Opening it pauses
input; close it before allowing desktop access again. Select an existing server
and confirm **Refresh tools** or **Reconnect**. The action retains the selected
session and exact server ID even if another session becomes active. Reconnect
uses the saved session configuration and may restart its server; no tool call
is replayed. Read status after completion or an uncertain outcome before
choosing another action. Native stdio workers remain unavailable.
