# Security

## Reporting a vulnerability

Please report security issues privately, **not** in a public issue: use
GitHub's [private vulnerability reporting][advisory] on this repository
(Security → Report a vulnerability), or email
[security@opentechf.org](mailto:security@opentechf.org). Include the version, and
the SQL or database file that reproduces the problem if you have one.

[advisory]: https://github.com/Open-Tech-Foundation/SQLDB/security/advisories/new

We aim to acknowledge a report within a week and to have a fix or a decision
within 30 days. Fixes land on the latest release; there are no long-term support
branches.

## The security model

SQLDB is designed to run SQL and open files it does not trust. The threats, the
guarantees and the limits are in the
[specification](docs/SPEC.md#6-security). Nothing is released yet, so none of
them holds today.
