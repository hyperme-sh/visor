# hypermesh-visor

`hypermesh-visor` runs desktop sessions on Linux and in native Windows and macOS apps. Open a session, then use the desktop operations available on that platform. Calls without a live session fail. See [platform status](#platform-status) for supported targets and feature differences.

Purpose, recipes, agent, skills, and secrets are sent when the session opens. Only secrets included in that call are loaded. Url/chain/ipfs *secret* sources stay 501. Vault `source: "mcp"` (role B) materializes via a short-lived MCP tool call.

Optional `mcp_profile` on `POST /session` attaches local MCP *tool* servers from `~/.config/hypermesh/mcp.json` and `mcp-profiles.json` (same files as `hypermesh mcp`). Stdio and HTTP/SSE servers are attached (`tools/list` on connect). Closing the session kills stdio children and drops HTTP clients. Project MCP config is imported only when `HYPERMESH_MCP_PROJECT` explicitly selects an absolute file path or a directory containing `mcp.json`; cwd and parent directories are never scanned. Review commands, arguments, environment, headers, and endpoints before selecting a file. User config wins duplicate server IDs, and profile membership still controls attachment. Invalid selections fail closed. See [MCP configuration and trust](docs/mcp-discovery.md). Negotiated tool-list notifications refresh catalogs in the background; HTTP sessions retain their session/version headers. See the same guide for supported protocol versions and transport limits. A profile with `gateway: true` attaches only `docker-gateway`. `GET /session/{id}/mcp` returns the attached profile, servers (with `healthy` and `refreshing`), and tools. `POST /session/{id}/mcp/refresh` with `server` and `action` (`refresh` or `reconnect`) updates the paginated tool catalog or explicitly reconnects without replaying tool calls. `GET /companion` includes prefer-MCP fields: `mode` (`mcp:<id>` when a healthy binding matches the focused app, else the desktop verb), `mcp`, `prefer_mcp`, `focused`, and `mcp_match` (selection/fallback reason, winning binding index, and match counts). Focused-app detection uses X11 `WM_CLASS` and best-effort Wayland probes (Hyprland `hyprctl`, Sway `swaymsg`, KWin `qdbus`). Bindings live in `mcp-bindings.json`. `POST /session/{id}/mcp/call` invokes a tool with `approve`/`deny`; `GET /mcp-audit` lists server, tool, decision, and outcome only (never env or arguments). Vault locator is `server/tool` in `mcp.json` (role B — separate from session tool attach).

Use **MCP profiles** in the companion menu (or `hypermesh-companion --mcp-profiles`) for graphical profile creation, server membership, gateway mode, active selection, and deletion. Source installations need `zenity`. Saves preserve hidden overrides and require renewed trust for edited profiles. See [graphical profile editing](docs/mcp-discovery.md#graphical-profile-editing).

Use **MCP servers** (or `hypermesh-companion --mcp-servers`) to create, patch, enable/disable, or delete user server definitions while keeping existing private values hidden. Use **MCP trust** in the companion menu (or `hypermesh-companion --mcp-trust-gui`) to preview configuration sources and precedence, select Cursor, VS Code/Insiders user and named-profile configuration, Zed custom servers, Devin Local, or Junie user configuration (JSON or JSONC), persist approval for future sessions, or revoke it. Previewing never starts servers. Arguments and secret values stay hidden; review the source files privately before approval. The terminal trust screen remains available with `--mcp-trust`. See [discovery and trust](docs/mcp-discovery.md#review-discovery-sources-in-the-companion) for profile selection, restart behavior, and limits.


`hypermesh-desktop-mcp` is an inverse stdio MCP that wraps visor view/mouse/type for external agents. It uses the control socket by default. `HYPERMESH_VISOR_URL` selects the opt-in TCP listener, and `HYPERMESH_SESSION_ID` names the session.

Its `view` tool returns a PNG image content block. `mouse_scroll` scrolls at an
explicit pixel target in signed wheel ticks (at most 128 total ticks per call). Pointer tools require integer
root-window coordinates; malformed arguments are rejected before desktop access.
Backend failures remain tool errors, including pause/partial-progress details.
See the [inverse MCP contract](docs/verb-contract.md#mcp-preference-and-inverse-adapter)
for limits and supported tools.


## Platform status

The tables track implementation on `main`. Versioned releases contain the features
at their tagged revision. Development bundles are built and checked in CI.

### Build targets

| Platform | CPU | Distribution |
| --- | --- | --- |
| Linux desktop | x86_64, arm64 (aarch64) | glibc binary, Debian and RPM packages. See [release packages](#release-packages). |
| Linux headless | x86_64, arm64 (aarch64) | Native glibc and musl CI builds, Alpine APK and static bundles, and a runtime image. Includes Conductor and omits desktop operations. See [headless builds](docs/headless.md). |
| Windows desktop | x64 and ARM64 | Native unsigned [portable ZIP and per-user installer](native/windows/README.md) for each CPU. |
| macOS desktop | Apple Silicon (arm64) and Intel (x86_64) | Native [app ZIP](native/macos/DISTRIBUTION.md) for each CPU on macOS 15 or later. The app is signed ad hoc. Developer ID signing and notarization are tracked in [#84](https://github.com/hyperme-sh/visor/issues/84). |

### Desktop features

| Feature | Linux x86_64 and arm64 | Windows x64 and ARM64 | macOS Apple Silicon and Intel |
| --- | --- | --- | --- |
| Screen capture (`view`, `watch`) | X11 or Wayland Screenshot portal | Native capture after local Allow. The interactive Windows capture and input contract runs on x64 while [the hosted ARM64 desktop focus issue](https://github.com/actions/runner-images/issues/14069) remains open. | Native capture with Screen Recording permission and local Allow |
| Mouse, keyboard and physical-input pause | X11. Native Wayland input requires a [physical-input pause signal](docs/wayland-input.md) tracked in [#17](https://github.com/hyperme-sh/visor/issues/17). | Native input and pause after local Allow. Elevated windows and secure desktops are refused. | Native input and pause after local Allow, with Accessibility and Input Monitoring permissions. |
| Audio capture (`listen`) | PulseAudio-compatible desktop audio | Unavailable | Unavailable |
| Companion UI | Floating and compact companion. On Wayland the window requires XWayland. | Tray icon and control window | Menu-bar icon and optional floating companion with Reduce Motion support |
| Automation pointer | X11 overlay hides the system cursor while active | Click-through overlay alongside the system cursor | Click-through overlay alongside the system cursor |
| [Installed companion packs](docs/companion-packs.md) | Appearance and cursor art plus prerecorded voices. Offline picker with independent appearance and voice choices. | Offline appearance and voice picker in the tray, with cursor art and local speech cues. | Offline appearance and voice picker in the menu bar, with floating art, cursor sprites and local speech cues. |
| [Community pack catalog](docs/companion-packs.md#browse-community-packs) | Browse, preview artwork and voice, download, and remove installed packs | Browse, preview artwork and voice, download, and remove installed packs | Browse, preview artwork and voice, download, and remove installed packs |
| Community pack CI coverage | Browse, preview, install, replace, and remove published packs. Interrupted downloads and offline replacement recovery. Offline appearance and voice pairing when the catalog is unavailable or invalid. Fallback to bundled appearance and mute. | Browse, preview, install, replace, and remove published packs. Interrupted downloads and offline replacement recovery. Offline appearance and voice pairing when the catalog is unavailable or invalid. Fallback to bundled appearance and mute. | Browse, preview, install, replace, and remove published packs. Interrupted downloads and offline replacement recovery. Offline appearance and voice pairing when the catalog is unavailable or invalid. Fallback to bundled appearance and mute. |
| Session chooser and destinations | Session selection, forum, VS Code and CLI from the companion | Session selection, forum, VS Code and CLI via PowerShell or WSL | Session selection, forum and VS Code in the menu. CLI included in the bundle. |
| [MCP discovery and connections](docs/mcp-discovery.md) | Source review, connection controls, profile and server editors | Native source review and connection controls | Native source review and connection controls |
| MCP server transports | HTTP/SSE and stdio | HTTP/SSE. Isolated stdio worker tracked in [#29](https://github.com/hyperme-sh/visor/issues/29). | HTTP/SSE. Isolated stdio worker tracked in [#29](https://github.com/hyperme-sh/visor/issues/29). |
| [Managed companion sets](docs/companion-sets.md) | Save and restore Linux container companions | Unavailable | Unavailable |

Update the affected rows when a PR changes a desktop feature or adds a build
target. Link outstanding platform gaps so they stay visible. Contributors can
submit artwork and voices to [hyperme-sh/companion-packs](https://github.com/hyperme-sh/companion-packs).

See [downloads](https://hyperme.sh/visor),
[Linux v0.1.0 installation](docs/linux-v0.1.0.md),
[capability reference](docs/verb-contract.md), [MCP setup](docs/mcp-discovery.md),
[container deployment](container/README.md), [remote bot polling](docs/remote-bots.md),
and [report a problem](https://github.com/hyperme-sh/visor/issues/new).

## Public plugins

Build and run a sandboxed local tool using the [public plugin API](plugins/README.md),
which includes versioned schemas, a Rust SDK, an independent example, and a
conformance runner. A workspace grant supplies one admitted file read.
The [GitHub issue pilot](plugins/github-issue/README.md) supplies one public
issue from the account and repository selected by the session owner.

## Open-source tool catalog

Use `hypermesh-visor catalog list` to browse alternatives. The Linux catalog
can plan, install, check, and remove a local CPU inference runner on the
selected machine. [Catalog and installation guide](docs/tool-catalog.md).

## Linux build and tests

Stable Rust. The workspace tests do not need a display server.

```bash
cargo test --locked --workspace
cargo build --locked --release
./target/release/hypermesh-visor
```

Run the daemon as the logged-in user, not as root. It prints `control socket` and `companion socket` when those sockets are up. TCP stays closed unless `--tcp` or `HYPERMESH_TCP=1` is set. `--listen` then sets that loopback port (default `127.0.0.1:9847`).

### Display harness

Full display and container integration runs are owned by the [central nightly CI](docs/nightly-ci.md); PRs run unit and contract checks.

`ci/display/run.sh` drives the visor and the companion on a real display. The central nightly batch runs the same script as `visor-x11` and `visor-wayland`. View, mouse, type, and phase reads use `control.sock`. Automation start, stop, and resume from the harness stay on `companion.sock`. Each scenario has its own timeout. A failure leaves logs and a capture (`xwd` on X11, `grim` on Wayland) in `display-logs/`. The harness ignores caller-provided `HYPERMESH_*` filesystem paths (`HYPERMESH_RUNTIME_DIR`, `HYPERMESH_CONFIG_DIR`, state and data directories, and any other path variable of that form) and creates private temporary directories with `mktemp`. It does not remove, chmod, or write outside those directories and `display-logs/`. Process ids that have to survive a scenario live in that private state directory. Xorg's display number comes from `-displayfd`; the harness does not read or remove `/tmp/.X*-lock`. The uinput helper runs as root and only creates the pointer and keyboard. Commands are lines on that process's stdin. The harness duplicates those pipe ends onto ordinary file descriptors right after the helper starts, so a scenario subshell still has them; bash closes the coproc descriptors themselves in a subshell. Each command takes a flock in the private state directory, and a write error, a read error, or a missing ack fails the scenario. It does not listen on a port. Companion start, pause, resume, and stop use the same kind of inherited pipe. That helper connects to `companion.sock` as the harness user and does not listen. While scenarios run, the harness polls `ss -ltnp` and fails if a process it started has a listening TCP socket. The visor is the exception only when its command line contains `--tcp`. Device modes stay as udev created them. `/dev/uinput` must not be world-writable, and its mode and owner at the end of the run must match the start. A permission change requires `HYPERMESH_DISPLAY_DEVICE_PERMS=1`, and the exit trap restores the saved mode, owner, and ACL. The harness does not call that path. A caller-provided `XDG_RUNTIME_DIR` is left unchanged. Cleanup stops every process this run started, and a pid is signalled only when `/proc` still shows that binary. A scenario timeout also stops that scenario's background HTTP jobs. Each scenario writes `http.body` and its status files under `display-logs/scenarios/<name>/`.

X11 uses Xorg with the dummy video driver. Injected mouse and type go through XTEST, and a small `xev` window checks that those events landed. Physical input is separate: the harness creates a pointer and a keyboard with `/dev/uinput` (`sudo modprobe uinput`, then `ci/display/uinput.py` under `sudo`). libinput attaches those nodes as slave devices. If libinput does not attach them, the same nodes are handed to the evdev driver. They are not the XTEST pointer or keyboard, and the harness does not pretend that XTEST input is physical. The companion's XTEST classification is what the pause and click scenarios exercise.

These display scenarios run only in the scheduled CI batch against main.
Do not invoke the harness manually on developer machines or shared hosts.
Infra provisions its dedicated runner and input-device prerequisites.


X11 scenarios: `uinput-channel`, `key-down-detects`, `inject-lands`, `stop-resume-during-type`, `uinput-key-pauses-type`, `uinput-move-pauses`, `pausing-click-does-not-ask`, `off-bug-toggles-menu`, `xtest-click-does-nothing`, `watchdog-pauses`, `held-release`, `auto-resume`, `tcp-start-without-poll`, `other-user-cannot-drive`. An unknown name exits non-zero and lists these names. `uinput-channel` runs inside a scenario subshell, moves the pointer through the inherited command channel, and expects the companion to pause. `key-down-detects` holds an XTEST key down with no up and checks that `key[$code]=down` is reported. `stop-resume-during-type` posts stop and then resume while a long type is still injecting; the type is cancelled and the phase is running again. `off-bug-toggles-menu` re-aims at the bug after the window grows upward and checks that two clicks open and close the menu while automation is off. `tcp-start-without-poll` posts `start` on the control socket with no companion poll and expects 503. That is the same rule as opted-in TCP. `other-user-cannot-drive` adds a second account with `sudo useradd` and checks that it cannot connect to either socket. It then restarts the visor with `--tcp` and checks that the account cannot read `api.token` and gets 401 on session, view, mouse, and type. A resume with that bearer is 403, or 501 on Wayland until #17.

`auto-resume` sets `HYPERMESH_AUTOMATION_RESUME_SECS` on the companion process so the idle resume is a couple of seconds. Unset, or set to anything that is not a positive integer, the companion keeps `automation_resume_secs` from `companion.toml`, or 120 seconds. That variable does not change the default.

Wayland starts sway with `WLR_BACKENDS=headless` and `WLR_RENDERER=pixman`. Sway binds its own `wayland-N` socket. The script reads that name from sway's log, or from a new socket in `XDG_RUNTIME_DIR`. It does not wait for a client-side `hm-display` name. If sway does not provide Xwayland, weston `--backend=headless --socket=hm-display` is the fallback. `start`, `mouse`, and `type` must fail with the issue #17 error, and the companion must still be running. Portal and libei checks are a skipped placeholder in that script until issue #17 lands. An unknown Wayland scenario name exits non-zero and lists `wayland-refuses-automation`, `portal-libei`, and `other-user-cannot-drive`.

## Release packages

Pull requests and `main` build CI artifacts for both CPUs on Linux, Windows,
and macOS. Linux CI packages append `~ci.` and the commit to the `Cargo.toml`
version. A hand-pushed `vX.Y.Z` tag must match the `Cargo.toml` version on
`main`. It publishes the qualified native packages as a TEST prerelease,
including the CLI and Conductor builds in the packages.

The manual `promote.yml` workflow accepts an existing `version` on a dispatch
from `main`. The promotion job signs in to `ghcr.io` with its GitHub Actions
token and `packages: read` permission before checking the registry digest
against the signed container image record for the tag's commit. It verifies the
signed manifest for the native downloads, then marks the release latest
and appends the `hypermesh-promotion` block. Main CI publishes immutable
`sha-<commit>` tags and `:latest` on the current main tip; git tags also publish
`vX.Y.Z` container tags. GitHub Releases serves the production desktop packages.

To verify an external download, resolve GitHub's latest release to its version
and download `native-release-manifest.json` from that version. Verify the
attestation and compare each download with its SHA-256 in `.assets`. Verify
the attestation certificate's `runInvocationURI` against the run and attempt
in `.workflow`, and confirm that attempt succeeded before using the download.
Replace `vX.Y.Z` below with the resolved version.

```sh
gh attestation verify native-release-manifest.json --repo hyperme-sh/visor \
  --signer-workflow hyperme-sh/visor/.github/workflows/release.yml \
  --source-ref refs/tags/vX.Y.Z \
  --source-digest "$(jq -r .source_sha native-release-manifest.json)" \
  --deny-self-hosted-runners --format json
```

Creating or changing a version tag or release requires the owner's explicit
authorization for that version and action. Do not recreate the existing
`v0.1.0` tag.


Choose the download for your OS and CPU on [GitHub Releases](https://github.com/hyperme-sh/visor/releases).

- Linux desktop packages use `hypermesh-visor-<x86_64|aarch64>.deb` or `.rpm`. The same name without an extension is the standalone Visor binary.
- Linux headless downloads use `hypermesh-visor-headless-<x86_64|aarch64>`. See the [headless package guide](docs/headless.md).
- Windows uses `hypermesh-visor-windows-<x64|arm64>-unsigned.zip` or the corresponding `hypermesh-visor-<version>-windows-<x64|arm64>-unsigned-setup.exe`.
- macOS uses `hypermesh-visor-macos-<arm64|x86_64>.zip` with an ad-hoc-signed app for macOS 15 or later.
- `checksums.txt` contains the SHA-256 hashes for release downloads.

The packages install `/usr/bin/hypermesh-visor`, `/usr/bin/hypermesh`, `/usr/bin/hm`, `/usr/bin/hypermesh-companion`, and `/usr/bin/hypermesh-desktop-mcp` when present in the build. They do not start the visor. The companion is started for a graphical login from `/etc/xdg/autostart`. Run the visor as the logged-in user. Builds run on Ubuntu 24.04, the same userspace generation as the AGX JetPack 7 image.

The raw release assets `hypermesh-visor-x86_64` and `hypermesh-visor-aarch64` stay the visor binary. The `.deb` and `.rpm` names are unchanged and are the packages that contain the visor, the CLI, and the companion.

## Desktop companion

The Linux `hypermesh-companion` shows the bundled bug by default. You can install, edit, and share [companion packs](docs/companion-packs.md) for custom artwork, cursor sprites, and prerecorded voices. The bundled animation uses the `400x520` frames and timing in [`companion/assets/states`](companion/assets/states/README.md).

| State | When it shows |
| --- | --- |
| idle | The visor is reachable and was used recently, and while an automation is paused |
| automation | The visor is driving the desktop, or a caller started an automation |
| upgrading | An updater published that notice (see below). This wins even if the visor is down |
| disconnected | The visor does not answer. Three missed polls in a row count as down |
| sleeping | The visor is up, nothing is driving, and neither the companion nor the open session has been used for `sleep_after_secs` (default 900) |

The menu's **Compact / expanded icon** action switches to a 96-pixel-wide bug
and saves `compact_mode` in `~/.config/hypermesh/companion.toml`. Hover shows
session/tool details and the current status. When Conductor reports complete
input/output counts, the icon shows the latest response counts and hover shows
exact values, including cached input when reported. Missing or invalid counts
stay unavailable; a new prompt clears the prior response counts. These are not
task totals or budget limits, which remain unavailable. Counts stay with their
session. Menus and the Continue prompt
stay expanded; clicking during automation keeps the existing pause behavior.
The **Session CLI** menu action opens a terminal bound to the active session.
It uses the installed `hypermesh` CLI and its existing renter credentials. Enter
one prompt per line; `/quit` or EOF closes the terminal. Each input line is limited
to 16 KiB. Failed prompts are not retried, and the terminal never follows a later
session automatically. The same entry point is
`hypermesh-companion --session-cli <session-uuid>`. Prompt text goes through a pipe; no prompt body, session credential or key
is added to command arguments. The generic **Open CLI** action remains available.

Compact mode starts off unless explicitly selected. This is the local compact
surface for #89; multi-companion selection and forum/editor/CLI destinations
remain separate work.

While a visor session is open it paints that session's purpose and the prefer-MCP mode (`mcp:<id>` when a healthy binding matches, else `view` / `watch` / `listen` / `mouse` / `type`) under the bug in a built-in bitmap face. It does not copy the screen into the window. Clicking it opens a short menu: a terminal running `hypermesh`, MCP profiles, MCP doctor, login, billing (`https://hyperme.sh/#pricing`), renting (`https://hyperme.sh/#offers`), the desk (`https://portal.test.hyperme.sh/dashboard/hypermesh`), Eyes follow, and Bug cursor. On a short display the window is capped to the screen and the wheel scrolls the rows, so the last item stays reachable. Eyes follow and the bug cursor are off unless that menu row turns them on. Both choices are stored in `~/.config/hypermesh/companion.toml` (`eyes_follow_pointer`, `bug_cursor`). Pupils track the pointer only on the idle animation, and only while a session is open and eyes follow is on. `sleep_after_secs` and `automation_resume_secs` (default 120) are read from that file when the companion starts. Polls and pause posts use the Unix socket `$XDG_RUNTIME_DIR/hypermesh/companion.sock` (directory mode 0700, socket mode 0600). `HYPERMESH_RUNTIME_DIR` overrides that directory. When `XDG_RUNTIME_DIR` is unset, both sides use `$XDG_STATE_HOME/hypermesh/run`, or `~/.local/state/hypermesh/run` when that is unset too. A path that does not fit in `sun_path` fails closed. Session tools and desktop MCP use the private control socket by default.
`HYPERMESH_VISOR_URL` explicitly selects authenticated loopback TCP; it does
not enable the daemon's TCP listener.

The bug cursor art is in [`companion/assets/cursor`](companion/assets/cursor/README.md). How it pairs with the automation state is [Automation mode](#automation-mode).

### Automation mode

The top-down bug cursor and the automation state are one behavior. The visor is the bug using VR to do the tasks.

While an automation runs, the companion shows the automation state and the pointer is the bug cursor. The system sprite is hidden for that time, and a click-through window follows the pointer so a window's own cursor, such as a text caret, does not cover the bug. That path leaves the root window's cursor as it was. If the overlay cannot be created, the companion sets the root cursor and restores the default cursor on the way out. A missing extension is logged once and further overlay attempts stop. The click point is the antenna tip in `hotspot.json`. The cursor plays crawl, fly (a long move, or a fast one), reach, click, type, and busy from the latest drive sample. Reach shows only after a move has settled and that move's JSON set `"clickable": true`. The visor does not discover clickable targets. Busy shows while the automation is running and the latest sample is not a fresh move, click, or type.

`POST /session/{id}/mouse` and `POST /session/{id}/type` enter `running` before the first desktop call, except while the injection backend is Wayland. Those calls are refused and do not enter `running`. `view`, `watch`, and `listen` do not. There is no separate automation runner. `POST /companion/automation` with `{"action":"start"}` or `"stop"` is that seam. `start` needs an open session. While a session is already driving, `start` keeps that session and does not move the quiet-poll clock. It uses the most recently touched session only when the gate is off. A TCP `start` or `resume` that would enter `running` needs a companion-socket `GET /companion` inside the watchdog window; otherwise it returns 503 `no recent companion poll` and does not grant a grace. During an injection that check uses the phase the controls already queued would leave, not the phase still published as `running`. A stale start or resume returns 503 and is not queued. Replaying the queue checks that poll against the clock at unwind, plus the keyboard latch and the session the action named. A start or resume whose poll has expired by then does not enter `running`, even when the poll was fresh at the moment the action was queued. `stop` ends the phase without closing the session. Closing the driving session ends a running automation. It does not clear a user pause. A close that arrives during an injection names that session and generation. A start during that call joins the same sequence, so the close does not clear the session the start named.

A real mouse move, button press, or key press pauses the automation. The companion posts `pause`. That pause publishes the new epoch and `paused` in one step, and it does not wait for an in-flight injection to finish. Each mouse or type request reads that snapshot once before it checks the phase, and checks the same value again immediately before every injection call, so a pause that lands after the request is admitted still cancels it. A TCP `stop` during an injection cancels it the same way and leaves the phase `running` until the call ends; it does not publish `off` underneath the call. Type reuses one keyboard connection and keymap for every chunk of the request. Type is sent in batches of 32 keystrokes, and one type request is limited to 4096 keystrokes. A drag longer than 64 px is sent as pointer steps on one connection, in batches of 16 between cancellation checks, and a drag of more than 4096 steps is refused. Pointer coordinates are rejected before that interpolation: X11 and the fixture allow the signed 16-bit range, and Wayland allows ±1,048,576. When the root window size is known, a coordinate outside that rectangle is refused the same way. The drive sample stores the pointer position after the injection when the backend can read it. Between batches the visor checks the latch and returns 409 with how many keystrokes or pointer steps were already sent. Buttons and keys that this request pressed are released in reverse order when the request finishes, including a success that left one down, and also on cancel, on a desktop error, and if the call panics. A click or a short drag notes its button before the desktop call. A type chunk notes each down, including an implicit Shift, before the chunk is sent. A key or button that is not down can still be released. A hold does not carry into the next request. A caller that needs a modifier puts the down, the keys, and the up in one body. After the pause has landed, mouse and type return 409 `{"error":"automation paused"}` and do not inject. XInput2 raw events whose device or source is an XTEST device are the visor's own input and are ignored. The core button press paired with that raw press is ignored as well, so an injected click on the companion does not pause the automation or activate a menu row. The visor publishes its injection backend on `GET /companion`, and the companion applies that before it reads queued raw events. While `backend` is `wayland`, automation is disabled until issue #17 lands. `POST /companion/automation` with `start` or `resume`, and session `mouse` and `type`, return 501 and the error `Automation is disabled on Wayland until the portal backend lands (#17)`. They do not inject. The portal pointer and keyboard code stays in the visor and is not called. The companion does not show the visor state. The menu shows that sentence, and the companion logs it once. If X11 cannot identify XI2 or the XTEST keyboard, the companion cannot see key presses. Every companion poll then sends `x-hypermesh-keyboard: 0`, and the companion also posts `no keyboard interrupt available` again whenever the visor instance nonce changes. It logs that sentence once and shows it in the menu. Accepting the report pauses any active phase and bumps the epoch, so an in-flight chunk stops at its next check. Finding the XTEST pointer without the keyboard still filters pointer motion and buttons, and it does not treat a synthetic key as a physical key. Finding the keyboard without the pointer keeps that key filter and uses the pointer fallback for motion and buttons. The visor then refuses `start`, `resume`, `mouse`, and `type` with 501 and that same sentence. Idle, sleeping, disconnected, and upgrading keep working, and the optional bug cursor still follows the pointer. `view`, `watch`, and `listen` stay available. If XInput2 or the XTEST pointer cannot be identified, the companion compares the pointer with the last drive point once the companion has been showing that sample for 150 ms, and pauses when it is more than 12 px away. While automation is off, that same pointer sample only refreshes idle time. It does not pause, and it does not become the baseline used once automation is running. A single poll is not enough: the move can reach the screen before that poll fetched the new drive, so the mismatch has to still be there on two later polls of the same sample. A new button in the pointer mask pauses too. The drive sample is published only after the visor has pressed and released, so a button that goes down once that sample is visible is a physical press. A press and release shorter than one frame can be missed, and this fallback cannot see key presses. Before `mouse` or `type` runs, the visor publishes `running` and `injecting` and bumps `inject_seq`. It clears `injecting` when the call finishes and publishes `last_settled_seq` for that sequence, including when the call fails, so a failed injection stops deferral on the next poll. While a sequence is still outstanding, the fallback defers button and displacement checks. Back-to-back injections share one 2 second budget from the last poll that showed no injection in flight, so a new sequence does not restart the wait. Samples seen during that wait are not copied into the baseline. When the injection settles, or the budget runs out, a move or a button change is judged against the pointer from before the deferral, or against a usable drive. A hung chain cannot suppress pausing past that budget. When there is no usable drive (just after start or resume, or a type sample with no pointer), the fallback keeps a live pointer baseline and pauses on a later move or button change. The injection marker keeps the visor's own move off that baseline until the wait ends. While paused, that fallback keeps watching the pointer and buttons against the sample taken when the pause began, and a later change restarts the resume timer. `resume` and `start` drop that drive sample and bump a resume sequence. The companion ignores a drive from the sequence before that transition, so a sample recorded between the resume and the poll that reports it still counts, and a later user move still pauses. The visor poll and those posts run on a side thread, so a slow reply does not freeze the cursor or hold the pause. Polls wait 40 ms while the automation is running or paused, and 250 ms otherwise. While the gate is running, the visor pauses if the companion socket has not completed a `GET /companion` within 2 seconds. A poll that arrives after that gap pauses before the poll is stored, so it does not refresh the heartbeat. Only that companion-socket poll extends the deadline. A transition into `running` that arrives on the companion socket grants one grace window of the same length. A TCP transition does not, and a TCP `stop` followed by `start` does not either. A TCP `start` while the gate is already running clears the drive and bumps the resume sequence, and it does not move that clock. `start` and `resume` do not wait for an in-flight injection. While a call is injecting they join the deferred sequence, and the newest control is what remains when the call ends: a stop posted after a pause ends `off`, a pause posted after a stop stays `paused`, and a companion start or resume posted after either stays `running`. A TCP start or resume that would re-enter after a queued stop, close, or pause returns 503 `no recent companion poll` unless a companion-socket poll is inside the window. A missing keyboard still ends `paused` when the phase it replays against is `running`. A later stop stays `off`: the keyboard report does not turn that `off` back into `paused`. Repeated reports of the same missing keyboard during one injection do not queue again. A start or resume with no injection in flight publishes immediately. Closing the driving session while an injection is in flight does not reset the gate until that call ends, and the close does not apply to a session it did not name. Shutdown bumps the epoch and waits about 2 seconds for the injection lock. The process exits within about 5 seconds even if a desktop call is still blocked inside one request, and the runtime applies that same bound when it shuts down after a clean return. The X server drops that client's grabs when the process exits. `HYPERMESH_COMPANION_POLL_MS` sets that window when it is a number from 200 to 60000; any other value keeps 2 seconds. A poll on the loopback TCP port does not count. The pause is the same latch as a user pause, so only a companion `resume` lifts it, and mouse and type return 409. That covers a companion that exited, a poll the companion could not read, and an accept loop that stopped taking connections. A truncated poll, or a 200 body the companion cannot parse, while automation is running or paused, posts `pause` and does not count as a disconnect. Session strings are capped at the API: purpose and names at 512 characters, instructions and recipe steps at 2048, and those lists at 16 entries. A longer field is a 400. `GET /companion` also clips those strings so one poll stays well under the companion's 256 KiB read. `GET /companion` caches the focused app for about 750 ms and refreshes it off the request worker, and only when a session is open, so an idle Wayland desktop does not spawn a focus helper. `mcp-bindings.json` is cached and stat'ed at most about once a second, and only re-read when its mtime changes. That read is not done while the sessions lock is held. On pause the companion drops the visor, shows idle, and the system cursor comes back.

While paused, clicking the companion bug asks whether to continue. The click that paused the automation does not open that prompt; Continue takes a later click. That ask happens only when the phase is still paused. If the snapshot has left paused, the click follows the phase on screen: a running automation pauses, and off toggles the menu. Continue posts `resume` and, on the pointer fallback, rebaselines to the pointer and button mask at that click. The button-up of every button that was down at Continue is ignored until each of those buttons is released, so holding Continue across more than one sample does not pause. A later press or move still pauses. A resume that fails while the visor socket is down is dropped: new input or a disconnect cancels the queued resume, and the local phase stays paused so input still restarts the timer. The companion does not replay that resume when the socket returns. The automation also resumes after `automation_resume_secs` (default 120) with no user input. A later `running` report follows that pause when its resume sequence is newer than the sequence at the pause, including when the poll skipped the `paused` state. A `running` report with the same sequence is from before the pause and is ignored. A `paused` report while a local resume is in flight is ignored when its resume sequence is the one that pause was based on, or older. A newer sequence is a re-pause and is followed. Further mouse or keyboard input during that wait keeps it paused and restarts the timer. On resume the visor state and the bug cursor come back.

`GET /companion` publishes `instance`, a nonce chosen when that visor process starts. When it changes, the companion drops its pause mark, resume marks, inject and settled marks, and the pointer baseline. If it was locally paused, that poll posts `pause` again and does not follow the new snapshot. The pause mark becomes the new snapshot's `resume_seq`, so the same sequence cannot undo the pause. A companion `pause` latches from any phase, including off. A TCP `stop` that lands first does not drop it, and a TCP `start` cannot clear it. Mouse and type stay blocked until a companion `resume` or a companion `stop` on the socket. Resuming a pause whose driving session was closed assigns the session selected for that resume. With no session left, the phase ends as off.

| Case | What the companion does |
| --- | --- |
| Start, or resume, with no usable drive | The first pointer sample is the baseline. A later move of more than 12 px, or a button change, pauses. |
| Type sample with no pointer | The same baseline. The type coordinates are not a target. |
| Click or drag in flight | Button and displacement checks wait while an injection is outstanding. The whole chain shares one 2 second budget from the last quiet poll. Samples during the wait stay off the baseline. |
| Failed mouse or type | `last_settled_seq` catches up to `inject_seq`, and the next poll classifies immediately. |
| Click or drag after that drive is visible | Displacement is compared with the drive and has to survive two later polls. Age is how long the companion has been showing that sample. A button pauses only when it is newly pressed. |
| Injection still open after 2 seconds | Checks resume against the pointer from before the deferral, so a move during the wait still pauses. |
| TCP `start` clears the drive | The baseline still pauses on a later physical move. |
| Re-pause while a resume is in flight | A paused snapshot counts when its `resume_seq` is newer than the pause. The same or an older sequence is ignored. |
| Backend is Wayland | Automation stays off until issue #17. The companion does not enter the visor state. Idle, sleeping, disconnected, upgrading, and the optional bug cursor keep working. |
| Reconnect | The same `resume_seq` does not undo a local pause. A newer running snapshot follows. |
| Visor process restarts | `instance` changes. Resume, pause, and inject marks and the pointer baseline reset. A local pause is posted again instead of following the new running snapshot. |
| TCP stop, then companion pause | The pause latches from off. A later TCP start stays refused, and mouse and type stay blocked until a companion resume or stop. |
| Missed poll | The poll epoch does not bump, so a displacement does not confirm. |
| Automation off, fallback pointer | Movement and button changes refresh idle time. They do not pause. |
| Pause during a long type or drag | The pause does not wait for the injection to finish. The next batch stops, the response is 409 with a partial count, and buttons or keys that request pressed are released. A desktop error or a panic releases them too. |
| Key or button left down | The request releases it when the request finishes. The next request does not inherit that hold. |
| Companion poll goes quiet | While running, about 2 seconds without a companion-socket poll pauses the automation. Only a companion resume lifts it. Mouse and type return 409. A TCP poll does not refresh the timer, and a TCP start while already running does not either. A TCP start from off returns 503 `no recent companion poll` unless a companion-socket poll landed inside the window, and repeating stop and start does not extend it. |
| Companion poll does not parse | A truncated read or a 200 body that does not parse, while automation is running or paused, posts pause. The companion stays on the last snapshot instead of dropping to disconnected. |
| Pointer coordinate out of range | The request is refused with 400 before any drag step is built. Nothing is injected. |
| Continue held across a pointer sample | The fallback baseline becomes that sample. Releasing every button that was held at Continue does not pause. A later press or move does. |
| No keyboard interrupt | Every companion poll reports it, and the post is sent again when the visor instance changes. The gate treats the report as a level: the change from available to unavailable pauses a running phase and bumps the epoch once. Further polls in that injection do not queue another pause, and replaying the report does not turn `off` back into `paused`. Start, resume, mouse, and type return 501 `no keyboard interrupt available`. The menu shows that sentence. |
| Stop during an injection | The epoch bumps and the phase stays until the call ends. A later pause stays paused. A stop posted after that pause ends `off`. A start or resume during the call is in that same sequence, so the newest control remains. |
| Session close during an injection | The poll does not reset the gate. The close is applied when the call ends, and only to the session it named. |
| Late companion poll | A gap that already exceeded the timeout pauses, and that poll is not stored as a new heartbeat. |
| New running stretch | A companion-socket transition from off or paused into running grants one grace window. A control-socket or TCP transition does not. A control-socket or TCP start while already running does not move that clock. Only a companion-socket poll extends it. |
| Physical input, then an off poll | Queued XInput is judged against the phase already on screen. A pause from that input is still posted when the new snapshot is off. |
| Physical input before the first running snapshot | That queued event is also judged against the incoming phase. An off-to-running transition in the same frame still pauses. |
| Physical input, then a newer running snapshot | The same event is classified again when the snapshot is running, including when that snapshot lifted the pause in this frame. The companion pauses that stretch instead of showing running until the pause post returns. |

Phase, epoch, the inject marker, the quiet-poll clock, and the driving session live on one gate. Injection threads only read a published snapshot between chunks.

| From | To | What happens | Who |
| --- | --- | --- | --- |
| off | running | `start` on the control socket or on opted-in TCP needs a companion-socket poll inside the watchdog window, or it returns 503 `no recent companion poll` and does not grant a grace. A companion-socket start grants one grace. `begin-inject` arms one window when none is recorded | companion socket, or the control socket / opted-in TCP after a fresh companion poll when the gate is not paused |
| off | paused | pause latches | companion socket |
| running | paused | pause, a late companion poll, the watchdog, or a missing keyboard | companion socket, or the watchdog |
| running | off | stop when nothing is injecting, or the driving session closes | companion socket, control socket, opted-in TCP, or close |
| running | off, after the call | stop or session close during an injection, replayed in the order they arrived. A newer stop ends off. A newer pause stays paused. A close applies only to the session and generation it named. A missing-keyboard report pauses only a running phase, so it does not turn that off back into paused | control socket, opted-in TCP, companion socket, or close |
| running or paused, during an injection | running, after the call | `start` or `resume` joins that sequence before any phase no-op. Admitted against the phase earlier controls would leave, a companion start or resume after a stop stays running, and a resume after a pause stays running. A control-socket or TCP start or resume that would enter `running` needs a companion poll inside the window, or it returns 503 and is not queued. A missing keyboard still ends paused | companion socket, or the control socket / opted-in TCP after a fresh companion poll |
| paused | running | resume or start | companion socket |
| paused | off | stop, or resume with no session left | companion socket |
| any | off | shutdown bumps the epoch, waits about 2 seconds for the injection lock, and the process exits within about 5 seconds | close |

Lifting a pause is reserved for the companion process running as the same user. Two sockets share one runtime directory, mode 0700: `$XDG_RUNTIME_DIR/hypermesh` (`HYPERMESH_RUNTIME_DIR`, or `$XDG_STATE_HOME/hypermesh/run`, or `~/.local/state/hypermesh/run`). Each socket is mode 0600. A path that does not fit in `sun_path` is refused. The owner is checked. A second visor leaves a live socket in place and exits with `visor already running`. The visor holds an exclusive lock on `companion.lock` for its lifetime.

`control.sock` is the control API: sessions, view, watch, listen, mouse, type, and start/stop/resume. The visor accepts a connection only when `SO_PEERCRED` uid equals its own uid, and then drops the connection before reading a request. That socket cannot lift a user pause. `companion.sock` is separate. The companion polls and posts there, with the same uid check. `resume`, and `start` or `stop` while the gate is paused, are accepted only on the companion socket. The same actions on the control socket are refused, including with a header, and deleting the driving session does not clear the pause. Pause itself is allowed on the control socket. `start` while the gate is off needs a companion-socket poll inside the watchdog window, and returns 503 `no recent companion poll` otherwise. A transient accept error is retried with backoff. A dead listener still stops the loop.

TCP is off unless `--tcp` or `HYPERMESH_TCP=1` is set. The port is loopback only (`--listen`, default `127.0.0.1:9847`). When TCP is enabled, the visor binds that port before it replaces a stale socket file, writes a new random bearer to `api.token` (mode 0600) in the runtime directory, and rejects every request that does not present it with 401 before any handler runs, including `/health` and unknown paths. The compare does not stop at the first mismatched byte. The bearer has the same privileges as the control socket: it cannot lift a user pause. When TCP is off, that token file is removed. Another OS user cannot connect to either socket and cannot read the token. Loopback alone does not keep that user out, which is why the port is closed unless this opt-in is set. `hypermesh-desktop-mcp`, the `hypermesh` CLI prompt, and `ci/verbs.sh` use the control socket unless `HYPERMESH_VISOR_URL` (or `--visor`) names the TCP base. `companion.toml` is TOML: `sleep_after_secs = 1_800` and `automation_resume_secs = 600 # ten minutes` are read as written. A write replaces the root key in the parsed table and saves it, so a trailing table keeps its own keys. An invalid value logs a warning and that setting stays at its default.

The native Windows app uses protected current-user named pipes. The native macOS app uses same-user Unix sockets. Each app keeps resume authority in its native UI.

Away from an automation the bug cursor stays off unless `bug_cursor` is true.

The system cursor is restored when the companion exits, when the visor is disconnected, and if the window loop unwinds. The X server also drops a client's cursor when the connection closes. The pointer change is the X11 cursor, including XWayland. A Wayland-native cursor that does not go through XWayland is left as it is.

Upgrading is not inferred. Publish it with `POST /companion/notice` and `{"notice":"upgrading"}` (`{"notice":"clear"}` removes it), or write the single word `upgrading` to `~/.config/hypermesh/companion-notice`. The window stats that file at most once a second and reads it only when the mtime changes. The rest of the frame loop does not touch the filesystem or spawn a process. Settings writes, login, and `xdg-open` run only from a menu click.

```mermaid
stateDiagram-v2
  state "Automation\nvisor on, bug cursor" as Automation
  state "Paused / idle\nsystem pointer" as Paused
  [*] --> Automation
  Automation --> Paused: user moves the mouse or types
  Paused --> Automation: click the bug and continue
  Paused --> Automation: 2 minutes with no input
```

Sign in opens your browser; after you approve, Hypermesh stores your session in your system keychain. On a machine without a browser, use `hypermesh login --device`.

The public Keycloak client is `hypermesh-native` in realm `controlplane` at `https://auth.test.hyperme.sh`. It has no client secret. It must allow the loopback redirect `http://127.0.0.1/callback` with any port (register that URI with no port; do not pin port 3000), require PKCE S256, and enable the device authorization grant. Sign-in requests the `openid` scope only. The refresh token is the normal SSO-session token, stored once under keychain service `hypermesh` and account `session`, which the CLI and the companion both read. Access tokens stay in memory. When the Keycloak session ends, Hypermesh clears that entry and asks you to sign in again. `hypermesh logout` revokes the refresh token and deletes the entry. The companion polls `GET /companion` on its Unix socket and does not put the session in the visor vault.

The window uses X11, including XWayland. It needs `DISPLAY`.

```bash
curl --unix-socket "${XDG_RUNTIME_DIR}/hypermesh/control.sock" \
  -s -X POST http://localhost/session \
  -H 'content-type: application/json' \
  -d '{"purpose":"look at the desktop","recipes":[],"agent":{"name":"local","instructions":""},"skills":[]}'
```

## Capability discovery and verb coverage

`GET /capabilities` describes implemented desktop operations, backend restrictions,
input limits, and inverse-MCP coverage without accessing devices. It requires the
normal transport authorization and does not grant permission or prove readiness.
See the [verb contract and task coverage audit](docs/verb-contract.md) for request
shapes, cancellation/retry rules, platform limits, and remaining gaps.

## Verb checks

`ci/verbs.sh` starts the daemon with `--fixture` and calls view, watch, listen, mouse, and type on the control socket. `ci/cross-user.sh` checks that TCP stays closed and that another Linux user cannot drive the desktop. The bodies are the same fixed HTTP requests. View and watch must return the frame in `tests/fixtures/view.png.b64`. Listen must return the audio in `tests/fixtures/listen.pcm.b64`. Mouse and type checks read the coordinates, buttons, and keystrokes written by the input path. GitHub Actions runs that script. It does not call a model.

`GET /session/{id}/feed` is the renter document for that session. It carries the latest desktop snapshot as a handle (`mime`, `seq`) and the terminal or IDE activity the visor already saw: focused app, typed text, named keys, mouse action, MCP server and tool, stream prompts, file names, and secret names. `GET /session/{id}/feed/snapshot` returns the PNG already captured by view or watch. It does not take another screenshot. Secret values and file bytes are not on the feed. The handle and the activity are what s3r.ch stores and shows. The PNG is not written into Gun.

`--fixture` does not attach to the logged-in desktop. Without it, the daemon is unchanged.

`ci/hypermesh-judge-hook.sh` is reserved for a later internal hyperme.sh test key that can run real tasks and judge them. Actions does not run it, and the script does not call that API.

## Prompt orchestrator

`POST /prompt` asks the orchestrator for a catalog id, then forwards the prompt through one door. `--default-model` (or `HYPERMESH_DEFAULT_MODEL`) is that id when the caller omits `model`. It starts as `llama-3.1-8b-q4`. An explicit id is checked against the in-tree catalog and the live net before any door. An unknown id is rejected.

`--supervisor-url` is the only door until `--supervisor-url-2` is also set. Two hosts need `--route CATALOG=URL`. A model with no route is not sent. A failed door is tried again only on another host that route already names. `--experts CATALOG` fans that id across both hosts and returns one answer: the first host, unless `--expert-answer CATALOG=URL` names the other. One expert failing fails the prompt.

A `kind: prompt` line on `POST /session/{id}/stream` is kept on the inbox and also enters that same pass. Secret and file lines do not. The audit row records the forwarded model, the door authority when one was selected, and a secret or PII finding without the secret value.

## Crash reporting

Optional first-party crash reports use the existing Azure Monitor workspace.
See [configuration, privacy and reporting limits](docs/crash-reporting.md).

## Container image selection

Container builds and CI select images by version or channel tag. CI checks
Dockerfiles, Compose files, and workflow image declarations for digest selectors.
A resolved digest may be recorded as provenance.

The Linux companion and native engine use x11rb 0.14 for X11 support.

Update the Capacitor core, CLI, Android, iOS and Swift packages together to 8.7.2.

Keep base64 0.23 aligned across the root, native engine and mobile Rust workspaces.
