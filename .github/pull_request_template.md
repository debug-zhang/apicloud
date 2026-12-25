## Summary

<!-- Briefly describe what this PR changes and why. -->

## Related Issue

<!-- Link any related issues, e.g., Closes #123 -->

## Type of Change

- [ ] Bug fix (non-breaking change that fixes an issue)
- [ ] New feature (non-breaking change that adds functionality)
- [ ] Security hardening or RBAC/quota fix
- [ ] Performance improvement
- [ ] Documentation or community files
- [ ] Refactor, build, or chore

## Verification

<!-- Describe the tests and checks you ran locally (and note any environment requirements). -->

- [ ] Backend: `cd backend && cargo clippy --workspace --all-targets -- -D warnings`
- [ ] Backend: `cd backend && cargo test --workspace` (with `TEST_DATABASE_URL`, `TEST_REDIS_URL`, and `APICLOUD_ALLOW_DESTRUCTIVE_TESTS=1` when targeting the local `apicloud` dev DB)
- [ ] Frontend: `pnpm --dir frontend typecheck && pnpm --dir frontend test && pnpm --dir frontend build`
- [ ] Setup script (if modified): `/bin/bash -n backend/crates/apicloud-server/assets/codex-apicloud-setup.sh`

## Checklist

- [ ] This change aligns with APICloud's scope and [CONTRIBUTING.md](https://github.com/debug-zhang/apicloud/blob/main/CONTRIBUTING.md).
- [ ] Added or updated unit/integration tests for behavioral changes.
- [ ] Updated `README.md` / `README_CN.md` if configuration, setup, or user-facing behavior changed.
- [ ] Verified no secrets, `.env*` files, private credentials, or environment-specific local files are included.
- [ ] Confirmed my contribution complies with the [MITNC-1.0 License](https://github.com/debug-zhang/apicloud/blob/main/LICENSE).
