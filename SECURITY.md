# Security policy

**English** · [简体中文](docs/zh/security-policy.md)

## Supported versions

| Version | Security fixes |
|---|---|
| [Latest stable release](https://github.com/beautifulrem/tdl-next/releases/latest) | Yes |
| Older releases and pre-releases | No. Please update. |
| Go `tdl` ([`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch) | No |

## Report a vulnerability

Please do not use public issues, discussions, or pull requests. Open a [private security advisory](https://github.com/beautifulrem/tdl-next/security/advisories/new) and include:

- the output of `tdln version`, and your operating system;
- the smallest steps that show the problem, with made-up data or the test server `tdl-mock-dc`;
- what an attacker could gain, such as credentials, files outside the download folder, or access to `dl --serve`.

Never attach real session files, `tdata` folders, backups, or phone numbers.

We aim to answer within 72 hours. We publish the details together with you once a fix is released.

## More

[Security design](docs/security.md) explains how `tdln` protects accounts and files, and what is out of its reach.
