# Mobile session binding spike

For #100, `core` wraps the existing Rust `SessionStore` through UniFFI and
generates Swift and Kotlin interfaces. It is an isolated Cargo workspace so
desktop keyring features cannot be unified into the mobile build. The lockfile
pins the generator and libraries together. It builds static and dynamic libraries
with a stable Rust toolchain; the desktop workspace's minimum compiler claim does
not cover this spike.

Native apps implement `NativeSessionStore` using their secure storage owner and
pass it to `MobileSession`. The callback must be thread-safe and return a fixed
`Unavailable` error when storage is locked, denied or absent. Rust maps storage
failures to fixed messages, rejects empty/control-containing/oversized credentials,
and never caches the stored token. There is no file or desktop keyring fallback.
The native owner is trusted code: it must not log callback arguments or persist
them outside its secure store. UniFFI strings cross native/Rust memory; this spike
does not promise zeroization of copies made by generated language runtimes.

`hasStoredSession` reports storage presence only. It is not proof of device
enrollment or a service grant. `storeRefreshToken` is for the native auth owner
after authorized sign-in; it does not authenticate supplied strings.
`clearLocalSession` deletes locally and does not revoke a remote grant. The auth
owner must perform remote revocation separately. No credential getter is exported
on `MobileSession`.

Generate bindings from the host library, for example on Linux:

```sh
cargo build --locked --manifest-path mobile/core/Cargo.toml --features bindgen
mobile/core/target/debug/mobile-bindgen generate --no-format \
  --library mobile/core/target/debug/libhypermesh_visor_mobile.so \
  --language swift --language kotlin --out-dir /tmp/visor-mobile-bindings
```

Use the `.dylib` on macOS. The generator's `bindgen` feature is host-only and is
not enabled for iOS/Android builds. See [UniFFI's foreign trait
documentation](https://mozilla.github.io/uniffi-rs/next/proc_macro/traits.html).

CI runs Rust units and generated Swift/Kotlin callback contracts using fixture
keys and stores (including encrypted temporary files), builds the core for iOS ARM64 and Android ARM64/API 26, and generates
both language interfaces. The Kotlin contract runs on the hosted Linux JVM;
it is not an Android app test.
The iOS/Android libraries are build checks, not store packages or installed apps.

SociACL device enrollment, native UI, VPN,
Conductor/AIuditor routing, intents/sharing, sensors and model execution remain
unimplemented. This spike opens no listener, launches no browser, contacts no
service and requests no device permissions. It does not implement the shared
vault in #37. Signing and store distribution remain deferred.

## Apple Keychain adapter

Compile `apple/KeychainSessionStore.swift` into the same native app module as the
generated Swift binding, then pass `try KeychainSessionStore(service: appService,
account: activeAccount)` to `MobileSession`. The app supplies a stable private
namespace for its active account; changing accounts must not reuse another
account's key. The adapter implements only token storage, not sign-in or account
selection. Do not expose its internal test backend as a runtime setting.

Items use the data-protection Keychain, disable synchronization, and set
`kSecAttrAccessibleWhenUnlockedThisDeviceOnly`. Apple documents this class as
accessible while unlocked and not migrated to another device; it does not require
a passcode. See [Apple's accessibility documentation](https://developer.apple.com/documentation/security/ksecattraccessiblewhenunlockedthisdeviceonly).
No shared access group is selected. An `LAContext` with interaction disabled
prevents callback-driven authentication prompts; the native auth UI owns any
interactive authentication. Locked, denied, unavailable, malformed or missing
entitlement responses fail closed with fixed errors. Only item-not-found means
an absent session.

Writes update in place, preserve the previous item on an OS refusal, and never
delete first. A duplicate-add race gets one bounded update retry. Calls are
serialized, reads are uncached, and deleting an absent item is idempotent.
No credential is stored in preferences, files, logs or a fallback keychain.
This adapter makes no Secure Enclave, biometric-presence or memory-zeroization
claim. Local deletion still does not revoke the service-side grant.

CI exercises the adapter through generated Swift/Rust bindings with a recording
Keychain backend and compiles it against the iOS SDK. Those are unit/contract and
build checks; they do not access a user's Keychain, sign an app, or establish
installed-device behavior. Device storage and entitlement validation remain part
of native app delivery. Signing stays deferred.

## Android Keystore adapter

Compile `android/AndroidSessionStore.kt` and `android/EncryptedSessionStore.kt`
with the generated Kotlin binding. Pass `androidSessionStore(appContext,
accountNamespace)` to `MobileSession`. The namespace must identify the auth
owner's complete account scope, including issuer/tenant where applicable; it
must not be reused for another account. The factory hashes the app package plus
that namespace into a private filename and Keystore alias. It accepts only
credential-protected app storage and Android API 28 or newer. The Rust core's
API 26 build remains separate from this adapter's minimum.

The app's `noBackupFilesDir/visor-sessions` holds only versioned AES-256-GCM
ciphertext, a fresh provider-generated 12-byte nonce, authentication tag and
non-secret lock files. The namespace and format version are authenticated data.
The key is generated in Android Keystore and is never exported; there is no
software-key or plaintext fallback. No hardware-backed, StrongBox or biometric
presence claim is made. The key requires an unlocked device, and the adapter
also checks lock state before operations. Key failures return fixed errors.

Android documents availability bugs for unlocked-device-required keys on
Android 12–14, fixed in Android 15. This adapter keeps the lock requirement and
fails closed on those failures. It does not replace a missing/invalidated key
while ciphertext exists. Recovery is explicit local deletion and authorized
sign-in; it never silently discards a credential. See the [Keystore API notes](https://developer.android.com/reference/android/security/keystore/KeyGenParameterSpec.Builder#setUnlockedDeviceRequired(boolean)).
The no-backup directory is excluded from Android Auto Backup, per [Android's
backup documentation](https://developer.android.com/identity/data/autobackup).

The file store serializes all instances/processes for one account with an OS
file lock. Busy access fails instead of waiting indefinitely. Writes stage
ciphertext privately, sync it and replace atomically; a failed encryption or
write preserves the prior token. Malformed, tampered, oversized, cross-account,
symlinked and keyless blobs are refused. Reads do not cache tokens. Local deletion
removes the ciphertext and its Keystore key, while leaving harmless lock files;
it still does not revoke a remote grant. Native/generated strings may leave
runtime copies, so no complete memory-zeroization promise is made.

Bugtest and CI run JVM contracts through the generated Kotlin/Rust boundary with
fixture keys. CI also compiles the real Android factory against SDK 35. These
checks do not claim Android Keystore, device backup or lock-screen validation on
an installed app. Native app delivery still needs those platform checks; APK
packaging, UI and signing remain unfinished/deferred.

## Android library artifact

The Linux session-unit CI job also builds an ARM64 development AAR containing
the generated bindings, native Rust core and Keystore adapter. Its bundle
includes source/binary hashes, checksums and dependency notices. Archive contracts
verify the exact native bytes, expected API classes, API 28 minimum, 16 KiB ELF
load alignment, and absence of injected manifest permissions/components. See
[Android library consumption](android/LIBRARY.md). It is a library artifact;
native apps, device enrollment, VPN, agent access and store signing remain open.

For a local build with Android SDK 35, NDK, Java 17 and Gradle 9.6.0 already
available, follow the CI job's binding-generation and ARM64 release-build steps,
then set `VISOR_MOBILE_BINDINGS` and `VISOR_MOBILE_ANDROID_LIB` to those exact
outputs before running `gradle -p mobile/android/library assembleRelease`.
The package script validates and bundles that AAR; it does not sign or publish.

## Apple mobile library artifact

The macOS session-unit CI job builds an unsigned XCFramework containing separate
ARM64 device and simulator static libraries, matching generated Swift sources
and the Keychain adapter. It compiles and links consumers from the packaged
files against both SDKs; it does not launch an app or touch a user's Keychain.
Platform/architecture metadata, original native bytes and generated headers are
checked before a checksummed bundle with source revision and dependency notices
is attached. See [Apple library consumption](apple/LIBRARY.md). Native apps,
enrollment, VPN, agent access and signing remain open.


## Phone machine enrollment

`MobileMachine` implements Plane's `/api/v1/hypermesh/client-machines` contract.
Use `androidMachineIdentity` or `appleMachineIdentity` with the signed-in owner's
complete issuer/tenant/account namespace and the configured HTTPS Plane origin.
Keep one instance for that namespace in the app's auth owner, off the UI thread.
The factory uses a separate secure-store entry from the OAuth session. An OAuth
refresh token is not a machine identity and cannot be read as one.

The app's native sign-in flow supplies the current tenant-bound owner session to
`enroll`. Keys and retry identifiers are persisted before any network request.
The core validates the returned device/key/tenant/authority bindings, signs the
existing machine proof, then stores the short-lived credential through the native
secure-store callback. `renew` uses that signing key without an owner bearer.
There is no exported token or private-key getter. HTTP responses are bounded,
redirects are disabled, and fixed errors omit network/store diagnostics.

`rotateSigningKey` saves the replacement before sending a rotation proof and
retains it if the response is lost. A retry uses a fresh nonce and can recover
using the saved replacement after the old key's overlap expires. `revoke` first
marks the local identity revoked and clears its token, then calls the owner-scoped
remote revocation route. Failure retains that local refusal for retry; successful
revocation deletes the secure-store entry. Losing keys needs owner revocation and
fresh enrollment. No fallback file, key recovery or automatic account substitution
is provided. `status.enrolled` describes the local bound record, not live service
permission. Native/Rust strings can leave transient memory copies.

Rust unit tests use a recording authority substitute with real Ed25519 signature
verification; they cover response loss, stored-key reuse, storage refusal, rotation
and revocation. Generated Swift/Kotlin contracts construct the new API without
network access. Native sign-in UI, WireGuard peer provisioning and authenticated
Conductor operations remain separate app wiring; this does not claim them ready.


`MobileOwnerSignIn` connects the existing `hypermesh-native` device grant to this
API. Native UI calls `begin` off-thread, opens its verified issuer URL in the
system browser and displays the user code, then calls `finish` off-thread.
Cancellation fences late results before secure-store writes. `enrollMachine`
refreshes that stored owner session, obtains the existing `/auth/switch-tenant`
grant for the explicitly selected tenant, and invokes machine enrollment. The UI
never receives an access/refresh token. `revokeMachine` uses the same current owner
flow. `androidOwnerSignIn` and `appleOwnerSignIn` isolate the OAuth entry by account,
issuer and auth origin. Issuer/auth/Plane URLs come from trusted app configuration.
These are app-callable flow APIs; signed applications and their view hierarchy are
not delivered by this library PR.
