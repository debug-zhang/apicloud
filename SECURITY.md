# Security Policy

## Supported Versions

Security fixes are maintained for the current minor release line and the `main` branch:

| Version | Supported |
| :--- | :---: |
| `0.2.x` / `main` | Yes |
| `< 0.2.0` | No |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues, pull requests, or public comments.**

To report a suspected vulnerability privately:

1. **Preferred — GitHub Private Vulnerability Reporting**:
   Open a private advisory at [Security Advisories](https://github.com/debug-zhang/apicloud/security/advisories/new).
2. **Alternative (Direct Email via Maintainer Profile)**:
   Sign in to GitHub and contact the repository maintainer privately using the public email listed on [@debug-zhang](https://github.com/debug-zhang)'s GitHub profile (GitHub hides profile email addresses from signed-out visitors).

Please include as much of the following information as possible (with real secrets, tokens, API keys, and private user data redacted):

- Affected component or endpoint (e.g., gateway auth, RBAC admin/team APIs, OAuth PKCE flow, Redis quota gate, proxy handling, setup script, or web console).
- APICloud version or commit SHA, plus deployment method (Docker Compose or source build).
- Step-by-step reproduction instructions or a minimal proof of concept.
- Potential security impact and any suggested remediation.

## Response Timeline

APICloud is maintained on a best-effort, public-interest basis:

- **Acknowledgment**: We aim to acknowledge new reports within **3 business days**.
- **Triage & Updates**: We aim to complete initial triage and share an assessment within **7 days**, followed by periodic updates until resolution.
- **Disclosure**: Once a fix is verified and published, we will coordinate public disclosure via a GitHub Security Advisory and release notes, crediting reporters if desired.

## Scope & Security Boundaries

### In Scope

- Authentication, JWT session handling, and API key verification bypasses.
- RBAC privilege escalation (Member, read-only Team Lead, Admin) and cross-team routing pool authorization bypasses.
- Client allowlist bypasses or quota/concurrency gate bypasses in Redis Lua scripts.
- Leaks or improper handling of encrypted upstream OAuth tokens or proxy credentials, or insufficient sanitization of error logs.
- SSRF, proxy traversal, request smuggling, or injection flaws (including in `codex-apicloud-setup.sh`).

### Out of Scope

- Misconfigurations in self-hosted deployments (such as weak bootstrap passwords, exposed `.env` files, unprotected PostgreSQL/Redis ports, or enabling `TRUST_PROXY_HEADERS=true` without a trusted reverse proxy).
- Vulnerabilities requiring existing root host access or direct PostgreSQL/Redis superuser access.
- Issues originating solely from upstream OpenAI services or third-party infrastructure.
- Risks arising from operating APICloud as a public commercial resale service, which is explicitly outside the project's design and supported use cases.

## Deployment Hardening Reminders

Before deploying APICloud for your team, review the [Configuration](README.md#-configuration) section of the README and verify that:

- `JWT_SECRET` and `ENCRYPTION_KEY` are generated with cryptographically strong 64-character hex values (`openssl rand -hex 32`) and never reused across environments.
- `TRUST_PROXY_HEADERS` remains `false` unless APICloud runs strictly behind a trusted reverse proxy (such as Nginx or Cloudflare) that overwrites client IP and forwarding headers; when enabled, prefer pinning `PROXY_IP_HEADER` (e.g. `cf-connecting-ip` or `x-real-ip`) and `TRUSTED_PROXY_CIDRS`.
- PostgreSQL and Redis are bound to private networks with strong passwords (and TLS enabled where traffic crosses hosts).
- Allowed organization email domains are configured in **Admin Console → Settings & Scheduling** (`/admin/settings`) (stored in PostgreSQL, fail-closed when empty).
