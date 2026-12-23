# Security policy

Omni is in alpha and has not been independently audited.

## Reporting a vulnerability

Please **do not** open a public issue for a security problem. Use GitHub's private reporting:
**Security → Report a vulnerability** on this repository.

Include what you found, how to reproduce it, and which release or commit you tested. Reports are
answered as soon as possible and published after a release with the fix is available.

## Scope

In scope: the Rust core, the Windows and Android apps, the native media module, the wire protocol and the release
build pipeline.

Out of scope: anonymity against a global network observer (Omni is not an anonymity network) and
attacks that need malware already running under the same user account on the device.

## Supported versions

Only the latest release gets fixes.
