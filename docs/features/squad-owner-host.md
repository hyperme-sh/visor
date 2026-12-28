# Linux TEST owner host

[HM-023](https://github.com/hyperme-sh/docs/blob/main/planning/roadmap.md)
uses [Visor #505](https://github.com/hyperme-sh/visor/pull/505) and the
[Conductor grant](https://github.com/hyperme-sh/conductor/pull/155).
This opt-in Chromium Native Messaging host has no TCP listener.

Use the standalone Conductor package at /usr/bin/conductor. Provision its
managed endpoints file at /etc/hypermesh/conductor.json with the existing
model tiers, prefix and fail-closed HTTPS AIuditor review URL. Never put
tokens there. Install packaging/squad-owner/owner.py executable in a trusted
location with Python 3.11+ and Zenity. Run its `configure EXTENSION_ID`
mode with the installed s3r.ch TEST owner extension ID. This writes an isolated
profile and registers sh.hyperme.squad_owner.json for this extension alone
in the user’s Chromium NativeMessagingHosts directory. Start Visor with
HYPERMESH_CONFIG_DIR set to ~/.config/hypermesh-squad-owner and the default private XDG runtime.
Review and approve squad-owner in the companion before use. It is never active
by default. Existing profiles and grants are untouched.

The authenticated parent starts `owner.py serve` and sends a single JSON line
on a private stdin pipe with owner (the linked SEA principal), grant (the
Conductor Grant for one existing assignment), aiuditor_token and aiuditor_tenant.
Read the ready line. Keep the writer open until sign-out or assignment change.
The helper closes the Visor session at EOF or expiry. Only a session reference,
scope, expiry and task references live in the private runtime directory.
The TEST extension can bind only to the matching owner and forum. Each read
prompts locally and uses the existing Visor approval or denial audit.
No retry or control operation is available. Close the parent pipe and remove
the native manifest to disable the bridge.
