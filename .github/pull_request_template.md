## What changed

<!-- One behaviour per PR. Refactors, features and fixes do not share a PR. -->

## Verification

- [ ] `tools/check.sh`
- [ ] `cargo xtask arch`
- [ ] `cargo xtask docs --check`
- [ ] `cargo xtask lint --base origin/main`
- [ ] `cargo xtask test`
- [ ] `cargo check --workspace --target aarch64-unknown-linux-gnu`

`HIL:` and `HIL Evidence:` are parsed by `.github/workflows/guardrails.yml`.
Tier-B paths require `HIL: PASS` plus real board evidence; `NOT_RUN` is only
accepted on draft PRs or `hil-pending/*` branches.

HIL: NOT_RUN
HIL Evidence:

## Risky paths

<!-- List changed paths that are Tier B per docs/design/gates.md, if any. -->

## Open items

<!-- FAIL / BLOCKED / UNVERIFIED items, with the command that produced them. -->
