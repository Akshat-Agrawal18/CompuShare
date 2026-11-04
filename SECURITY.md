# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub's private
vulnerability reporting:

1. Go to the repository's **Security** tab.
2. Choose **Report a vulnerability**.
3. Describe the problem, the affected version or commit, and how to
   reproduce it. A proof of concept helps but is not required.

Direct link: <https://github.com/Akshat-Agrawal18/CompuShare/security/advisories/new>

Do not open a public issue, pull request or discussion for a vulnerability
until a fix is released.

## What to expect

- We aim to acknowledge a report within 7 days.
- We will tell you whether we accept it as a vulnerability and keep you
  updated on the fix.
- We publish a GitHub security advisory and a CHANGELOG entry when the fix
  ships, and credit you unless you ask us not to.

CompuShare is maintained by a small team, so timelines are best effort.

## Supported versions

| Version | Supported |
| --- | --- |
| 0.2.x (the Rust and C++ rewrite) | Yes |
| 0.1.x (the Go implementation) | No. It is removed and should not be run. |

## Scope

In scope, for example:

- Anything that lets a non-member talk to a private swarm, or a revoked
  member keep access.
- Ways to make a node accept a model file, manifest, record, certificate or
  revocation list that does not verify.
- Memory-safety bugs in `cs-engine` or the Rust crates reachable from the
  network or from a model file.
- Escapes from the `cs-engine` sandbox on Linux or macOS.
- Problems in the release workflow, the signatures, or `scripts/install.sh`
  and `scripts/install.ps1` that could get unsigned or altered binaries
  installed.
- Access to the local API from another user or from a web page.

Known limits that are not vulnerabilities on their own (they are documented
in [docs/privacy.md](docs/privacy.md) and
[docs/threat-model.md](docs/threat-model.md)):

- A provider can read the prompts and responses it processes.
- On Windows the engine sandbox does not block network or file access.
- Traffic analysis can show who talks to whom and how much.

If you find a way to make one of these worse than documented, please report
it.

## Verifying releases

Release archives are signed with minisign. See the README's install section
and [docs/releasing.md](docs/releasing.md) for the public key and how to
verify a download by hand.
