# Security Policy

## Reporting a Vulnerability

Please **do not** report security vulnerabilities through public GitHub issues.

Use [GitHub Private Vulnerability Reporting](https://github.com/stopinet/orrery/security/advisories/new) on this repository to disclose issues confidentially.

Please include as much of the following as you can:
- A description of the vulnerability and its potential impact (e.g., credential exposure, Secret leakage, unintended cluster mutation, production guard bypass, terminal escape injection).
- Steps to reproduce or a minimal proof of concept.
- Orrery version, operating system, and Kubernetes version.

You can expect an acknowledgement within a few days and a coordinated fix before public disclosure.

## Supported Versions

Security fixes are provided for the latest minor release on the `0.x` line:

| Version | Supported |
| --- | --- |
| Latest release (`0.1.x`) | Yes |
| Older releases | No |

## Security Boundaries

Orrery runs locally using your existing kubeconfig and exec credential plugins:
- Orrery does not write cluster tokens to disk and redacts Kubernetes `Secret` values across the UI, diffs, and logs.
- Production contexts are locked read-only until explicitly unlocked for the current session; mutating actions are guarded with UID checks and `SelfSubjectAccessReview` pre-checks.
- Port forwards bind exclusively to `127.0.0.1`.
- Never attach raw kubeconfigs, bearer tokens, or Secret payloads to public issues or logs.
